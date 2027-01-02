use crate::analyzer::{damerau_levenshtein_bounded, has_accents, Analyzer};
use crate::clock::{Clock, Ticks, LONG, TURNS};
use crate::codec::{
    bm25f_score_from_qtf, from_whole_score, idf, pack_bm25f_tf, pack_bm25f_tf_3_norms,
    quantize_pseudo_tf, typed_gain, whole_score, B_BODY, B_CODE, B_HEADING, B_TITLE, TYPED,
    TYPED_GAIN,
};
use crate::doc::{DocInput, FacetCounts, FieldMask, FieldWeights, FilterSpec, IdFilter, SortBy};
use crate::fields::FieldList;
use crate::infix::{HAS_ACCENTS, IN_HEADING, IN_TITLE_CODE};
use crate::keyed::{hash_of, KeyedMap, KeyedSet, KeyedState};
use crate::own::order::{Order as SortOrder, SortValue, TableOrder};
use crate::own::tally::Tally;
use crate::own::{sort_key_of, Check, DiskOrder, Extras, FieldKind, OwnCount, SortKey, Table};
use crate::own_file;
use crate::query::typed::TypedWords;
use crate::query::{ScoreWindow, WINDOW, WINDOW_LAST, WINDOW_STEPS};
use crate::schema::IndexSchema;
use crate::segment::pack_status_key;
use crate::synonyms::Places;
use crc32fast::Hasher as Crc32;
use memchr::memmem;
use parking_lot::{Mutex, RwLock, RwLockReadGuard};
use rayon::prelude::*;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::cell::{Cell, OnceCell};
use std::cmp::Ordering as Order;
use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::{Deref, Range};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;

/// Length, checksum and tag before each payload.
const WAL_FRAME_HEAD: usize = 9;
const WAL_TAG_UPSERT: u8 = 1;
const WAL_TAG_DELETE: u8 = 2;
/// Upsert carrying a string key or stored extra fields.
const WAL_TAG_UPSERT_EXT: u8 = 3;
/// Added to the tag of each frame of a write but the last. What is left of a write that was stopped
/// halfway ends in such a frame, and is not read.
const WAL_MORE: u8 = 0x80;

#[derive(Serialize, Deserialize)]
struct WalExtDoc<D, S> {
    doc: D,
    #[serde(default)]
    key: S,
    #[serde(default)]
    extra: S,
}

/// About how many bytes the frame of `doc` takes: its text, the field names and some escapes.
fn wal_frame_size(doc: &DocInput) -> usize {
    let text = doc.title.len()
        + doc.heading.len()
        + doc.code.len()
        + doc.body.len()
        + doc.key.len()
        + doc.extra.len();
    text + text / 16 + 192
}

/// Writes `doc` in the exact JSON layout `serde_json::to_writer` produces for `DocInput`, using
/// SIMD-accelerated `answer::write_text` for the text fields.
fn write_wal_doc_json(out: &mut Vec<u8>, doc: &DocInput) {
    // Exhaustive destructure so any new field on `DocInput` fails to compile until added here.
    let DocInput {
        id,
        tenant_id,
        category,
        status,
        year,
        code,
        title,
        heading,
        body,
        key: _,
        extra: _,
    } = doc;
    out.extend_from_slice(b"{\"id\":");
    crate::query::push_number(out, *id);
    out.extend_from_slice(b",\"tenant_id\":");
    crate::query::push_number(out, u64::from(*tenant_id));
    crate::answer::write_text(out, ",\"category\":", category);
    crate::answer::write_text(out, ",\"status\":", status);
    out.extend_from_slice(b",\"year\":");
    crate::query::push_number(out, u64::from(*year));
    crate::answer::write_text(out, ",\"code\":", code);
    crate::answer::write_text(out, ",\"title\":", title);
    if !heading.is_empty() {
        crate::answer::write_text(out, ",\"heading\":", heading);
    }
    crate::answer::write_text(out, ",\"body\":", body);
    out.push(b'}');
}

/// `more` is `WAL_MORE`, or 0 for the last document of a write.
fn push_wal_doc(out: &mut Vec<u8>, doc: &DocInput, more: u8) -> std::io::Result<()> {
    if doc.key.is_empty() && doc.extra.is_empty() {
        return push_wal_frame(out, WAL_TAG_UPSERT | more, |out| {
            write_wal_doc_json(out, doc);
            Ok(())
        });
    }
    push_wal_frame(out, WAL_TAG_UPSERT_EXT | more, |out| {
        out.extend_from_slice(b"{\"doc\":");
        write_wal_doc_json(out, doc);
        crate::answer::write_text(out, ",\"key\":", &doc.key);
        crate::answer::write_text(out, ",\"extra\":", &doc.extra);
        out.push(b'}');
        Ok(())
    })
}

fn decode_wal_doc(tag: u8, payload: &[u8]) -> Option<DocInput> {
    if tag == WAL_TAG_UPSERT {
        return serde_json::from_slice(payload).ok();
    }
    let ext: WalExtDoc<DocInput, String> = serde_json::from_slice(payload).ok()?;
    Some(DocInput { key: ext.key, extra: ext.extra, ..ext.doc })
}

/// Maximum number of document slots a single L0 table can hold (`2^23 = 8,388,608`), matching the
/// 23 bits available for `place` above the 9-bit `packed_tf` in `L0Posting::place_and_tf`.
pub(crate) const MAX_L0_SLOTS: usize = 1 << 23;

/// Rejects writes that would exceed `MAX_L0_SLOTS` before touching the WAL or mutating the memtable.
fn check_slot_capacity(current_slots: usize, added_docs: usize) -> std::io::Result<()> {
    if current_slots.saturating_add(added_docs) > MAX_L0_SLOTS {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "memtable slot limit ({MAX_L0_SLOTS}) would be exceeded ({current_slots} + {added_docs}); flush or compact before writing more documents"
            ),
        ));
    }
    Ok(())
}

/// A document that has a word. There are about 60 for each document, so it takes only 8 bytes.
#[derive(Debug, Clone, Copy)]
pub struct L0Posting {
    /// `pack_bm25f_tf` in the low 9 bits, and above them the place of the document in its table. No table
    /// gets `MAX_L0_SLOTS` (2^23) places: `insert_batch` enforces capacity before WAL append, `make_room`
    /// empties a full one on native targets, and `HUGE_BATCH_DOCS` limits a batch.
    place_and_tf: u32,
    /// The position if there is one, as for most. Else `MANY` and where `L0Inner::positions` has their
    /// number, which they follow.
    at: u32,
}

#[cold]
#[inline(never)]
fn slot_overflow(place: u32) -> ! {
    panic!("memtable slot {place} exceeds MAX_L0_SLOTS ({MAX_L0_SLOTS})");
}

impl L0Posting {
    const MANY: u32 = 1 << 31;

    /// The place of the document in its table.
    pub const fn local_idx(self) -> u32 {
        self.place_and_tf >> 9
    }

    pub(crate) const fn packed_tf(self) -> u32 {
        self.place_and_tf & 0x1FF
    }

    /// The posting of a document at `place`, whose own positions begin at `base` in the table.
    #[cfg(test)]
    fn moved(self, place: u32, base: u32) -> Self {
        if (place as usize) >= MAX_L0_SLOTS {
            slot_overflow(place);
        }
        self.moved_in_range(place, base)
    }

    /// Same as `moved`, for callers that already verified `place < MAX_L0_SLOTS`.
    #[inline]
    fn moved_in_range(self, place: u32, base: u32) -> Self {
        debug_assert!((place as usize) < MAX_L0_SLOTS);
        let at = if self.at & Self::MANY == 0 { self.at } else { self.at + base };
        Self { place_and_tf: place << 9 | self.packed_tf(), at }
    }
}

#[derive(Debug)]
pub struct L0Doc {
    /// Shared with a flush, which reads it while searches go on.
    pub doc: Arc<DocInput>,
    /// The change of its table that replaced or deleted it, or `LIVE`.
    gone: u32,
    /// Where the version before it is, or `NONE`.
    before: u32,
}

const NONE: u32 = u32::MAX;
/// Later than every change.
const LIVE: u32 = u32::MAX;

/// Its lock is on another cache line. Every search changes that, and would otherwise take the line from
/// searches on other cores, which read `docs` for each match.
#[derive(Debug, Default)]
#[repr(align(128))]
pub struct L0Inner {
    pub docs: Vec<L0Doc>,
    /// Live documents of each customer.
    customers: KeyedMap<u32, u32>,
    /// The customer of each document in `docs`. Counting reads this for every match, and a whole
    /// document takes longer to reach.
    customer_of: Vec<u32>,
    /// How many changes there were. A batch is one, so that it is seen whole or not at all.
    changes: u32,
    /// Where the last version of each document is, also of a deleted one.
    id_to_local: KeyedMap<u64, u32>,
    live: usize,
    pub postings: KeyedMap<String, Vec<L0Posting>>,
    /// For each posting that has several positions, how many, then the positions.
    positions: Vec<u32>,
    surfaces: Surfaces,
    /// The lengths of title, code, body and heading, each added up over `docs`.
    lengths: [u64; 4],
    /// The own fields of `docs`.
    pub(crate) own: Table,
}

impl L0Inner {
    pub(crate) fn positions_of<'a>(&'a self, p: &'a L0Posting) -> &'a [u32] {
        if p.at & L0Posting::MANY == 0 {
            return std::slice::from_ref(&p.at);
        }
        let at = (p.at & !L0Posting::MANY) as usize;
        &self.positions[at + 1..][..self.positions[at] as usize]
    }

    /// The same with a look at the clock before a long list.
    pub(crate) fn places_of<'a>(&'a self, p: &'a L0Posting, ticks: &Ticks<'_>) -> &'a [u32] {
        let places = self.positions_of(p);
        if places.len() > LONG {
            ticks.look();
        }
        places
    }

    /// Marks a replaced or deleted document; returns `true` iff it was live.
    fn retire(&mut self, slot: u32) -> bool {
        let entry = &mut self.docs[slot as usize];
        let was_live = entry.gone == LIVE;
        if was_live {
            entry.gone = self.changes;
            self.live -= 1;
            if let Some(n) = self.customers.get_mut(&entry.doc.tenant_id) {
                *n -= 1;
            }
        }
        was_live
    }

    #[inline]
    fn canonical_key(&self, place: u32) -> CanonicalKey {
        let doc = &self.docs[place as usize].doc;
        (doc.tenant_id, self.place_key(place, doc), doc.id)
    }

    #[inline]
    fn place_key(&self, place: u32, doc: &DocInput) -> SortKey {
        self.own.sort_key(place).unwrap_or_else(|| key_without_fields(doc))
    }
}

#[cfg(test)]
thread_local! {
    /// How many times L0 `resolve_ids` ran on this thread (used by lazy/reuse regression tests).
    pub(crate) static ID_FILTER_RESOLVES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Dense offset bitset of local table slots covering
/// `[base_word * 64, (base_word + bits.len()) * 64)`.
struct PlaceBits {
    base_word: u32,
    bits: Vec<u64>,
}

impl PlaceBits {
    /// Builds a bitset from a non-empty sorted unique slice of local slots when dense enough
    /// to beat binary search without wasting memory on huge sparse slot spans.
    fn from_sorted(places: &[u32], ticks: &Ticks<'_>) -> Option<Self> {
        const SMALL_LINEAR_OR_BSEARCH: usize = 16;
        if places.len() <= SMALL_LINEAR_OR_BSEARCH {
            return None;
        }
        let base_word = places[0] >> 6;
        let end_word = *places.last()? >> 6;
        let words = (end_word - base_word) as usize + 1;
        // Allow up to 8 KiB unconditionally once `places.len() > 16`, or up to ~32 B/slot for
        // larger dense sets; fall back to `binary_search` on extreme sparse spans.
        if words > 1024 && words > places.len() * 4 {
            return None;
        }
        let mut bits = vec![0u64; words];
        for (i, &p) in places.iter().enumerate() {
            ticks.turn(i);
            let w = ((p >> 6) - base_word) as usize;
            bits[w] |= 1u64 << (p & 63);
        }
        Some(Self { base_word, bits })
    }

    #[inline]
    fn contains(&self, place: u32) -> bool {
        let word = place >> 6;
        let Some(idx) = word.checked_sub(self.base_word) else {
            return false;
        };
        self.bits.get(idx as usize).is_some_and(|&w| (w & (1u64 << (place & 63))) != 0)
    }
}

/// Membership set of resolved local table slots (`O(1)` bitset or small/sparse sorted `Vec<u32>`).
enum PlaceSet {
    Sorted(Vec<u32>),
    Bits(PlaceBits),
}

impl PlaceSet {
    fn from_sorted(places: Vec<u32>, ticks: &Ticks<'_>) -> Self {
        match PlaceBits::from_sorted(&places, ticks) {
            Some(bits) => Self::Bits(bits),
            None => Self::Sorted(places),
        }
    }

    #[inline]
    fn contains(&self, place: u32) -> bool {
        match self {
            Self::Sorted(v) => contains_sorted(v, place),
            Self::Bits(b) => b.contains(place),
        }
    }
}

/// Pre-resolved local slots for a `FilterSpec::id_filter` against one `L0Part`.
enum ResolvedIds {
    /// No ID restriction applies in this table (e.g. empty `exclude_ids` or none live here).
    All,
    /// Positive `ids` matched zero live slots in this table.
    Empty,
    /// Positive `ids` matched these sorted unique live slots (non-empty).
    Include { places: Vec<u32>, lookup: Option<PlaceBits> },
    /// Exclusion-only (`exclude_ids` without `ids`).
    Exclude(PlaceSet),
}

impl ResolvedIds {
    #[inline]
    fn allows(&self, place: u32) -> bool {
        match self {
            Self::All => true,
            Self::Empty => false,
            Self::Include { places, lookup } => match lookup {
                Some(bits) => bits.contains(place),
                None => contains_sorted(places, place),
            },
            Self::Exclude(excl) => !excl.contains(place),
        }
    }

    #[inline]
    fn included_places(&self) -> Option<&[u32]> {
        match self {
            Self::Empty => Some(&[]),
            Self::Include { places, .. } => Some(places),
            Self::All | Self::Exclude(_) => None,
        }
    }
}

#[inline(never)]
fn resolve_id_places(part: &L0Part<'_>, ids: &[u64], ticks: &Ticks<'_>) -> Vec<u32> {
    let mut places = Vec::with_capacity(ids.len().min(part.seen_live));
    for (i, &id) in ids.iter().enumerate() {
        ticks.turn(i);
        if let Some(place) = part.find(id) {
            places.push(place);
        }
    }
    if places.len() > 1 {
        ticks.sort(&mut places, u32::cmp);
        if places.len() > TURNS {
            ticks.tick((places.len() / 256) as u32);
        }
        places.dedup();
    }
    places
}

#[inline(never)]
fn resolve_ids(part: &L0Part<'_>, idf: &IdFilter, ticks: &Ticks<'_>) -> ResolvedIds {
    #[cfg(test)]
    ID_FILTER_RESOLVES.with(|c| c.set(c.get() + 1));
    if let Some(ref ids) = idf.ids {
        if ids.is_empty() || part.seen_live == 0 {
            return ResolvedIds::Empty;
        }
        let mut places = resolve_id_places(part, ids, ticks);
        if places.is_empty() {
            return ResolvedIds::Empty;
        }
        if let Some(ref ex_ids) = idf.exclude_ids {
            if !ex_ids.is_empty() {
                let ex_places = resolve_id_places(part, ex_ids, ticks);
                if !ex_places.is_empty() {
                    let excl = PlaceSet::from_sorted(ex_places, ticks);
                    let mut i = 0usize;
                    places.retain(|&p| {
                        ticks.turn(i);
                        i += 1;
                        !excl.contains(p)
                    });
                    if places.is_empty() {
                        return ResolvedIds::Empty;
                    }
                }
            }
        }
        let lookup = PlaceBits::from_sorted(&places, ticks);
        return ResolvedIds::Include { places, lookup };
    }
    if let Some(ref ex_ids) = idf.exclude_ids {
        if !ex_ids.is_empty() && part.seen_live > 0 {
            let ex_places = resolve_id_places(part, ex_ids, ticks);
            if !ex_places.is_empty() {
                return ResolvedIds::Exclude(PlaceSet::from_sorted(ex_places, ticks));
            }
        }
    }
    ResolvedIds::All
}

/// Looking up this many IDs of a filter takes less time than one search for the ID of a document in them.
const FIRST_IDS: u64 = 32;
/// Looking for one document in the list of a word takes less time than reading this many postings.
const READ_POSTINGS: usize = 32;

/// A filter as one table reads it.
pub(crate) struct TableFilter<'a> {
    /// `None` when it allows every document.
    filter: Option<&'a FilterSpec>,
    /// Whether it has conditions beyond `tenant_id` and `id_filter`.
    has_more: bool,
    /// Whether it has built-in ones among those.
    has_built_in: bool,
    /// The places of the documents in `filter.id_filter`. Looking them all up takes longer than a search
    /// for a rare word, so `first_ids` answers for the first documents.
    ids: OnceCell<Box<ResolvedIds>>,
    /// How many documents `first_ids` may still answer for. `None` before the first.
    first: Cell<Option<u32>>,
    own: Vec<(usize, Check)>,
    #[expect(
        clippy::box_collection,
        reason = "keeps TableFilter compact on the common non-OR search path"
    )]
    any: Option<Box<Vec<Vec<TableFilter<'a>>>>>,
    /// Of asking whether it allows one.
    steps: u32,
    ticks: &'a Ticks<'a>,
}

impl<'a> TableFilter<'a> {
    pub(crate) fn new(part: &L0Part<'_>, filter: &'a FilterSpec, ticks: &'a Ticks<'a>) -> Self {
        if filter.is_empty() {
            return Self {
                filter: None,
                has_more: false,
                has_built_in: false,
                ids: OnceCell::new(),
                first: Cell::new(None),
                own: Vec::new(),
                any: None,
                steps: 1,
                ticks,
            };
        }
        let own = if filter.own.is_empty() { Vec::new() } else { part.own.checks(filter, ticks) };
        let any = if filter.has_any() {
            Some(Box::new(build_any_table_filters(part, filter.any_groups(), ticks)))
        } else {
            None
        };
        let has_built_in = !filter.has_only_customer_ids_and_own_local();
        let has_more = has_built_in || !own.is_empty() || any.is_some();
        let steps = filter.steps();
        Self {
            filter: Some(filter),
            has_more,
            has_built_in,
            ids: OnceCell::new(),
            first: Cell::new(None),
            own,
            any,
            steps,
            ticks,
        }
    }

    /// Resolves and returns sorted unique live local slots allowed by a top-level positive `ids`
    /// filter, if any.
    #[inline]
    pub(crate) fn included_places(&self, part: &L0Part<'_>) -> Option<&[u32]> {
        let idf = self.filter?.id_filter.as_deref()?;
        self.resolved(part, idf).included_places()
    }

    #[inline]
    fn resolved(&self, part: &L0Part<'_>, idf: &IdFilter) -> &ResolvedIds {
        self.ids.get_or_init(|| Box::new(resolve_ids(part, idf, self.ticks)))
    }

    /// The postings in `list` of the documents whose IDs it lists, when those are so few that looking for
    /// each takes less time than reading the whole list.
    fn listed<'l>(&self, part: &L0Part<'_>, list: &'l [L0Posting]) -> Cow<'l, [L0Posting]> {
        let ids = self.filter.and_then(|filter| filter.id_filter.as_deref()?.ids.as_ref());
        let are_few = ids.is_some_and(|ids| ids.len() < list.len() / READ_POSTINGS);
        let Some(places) = are_few.then(|| self.included_places(part)).flatten() else {
            return Cow::Borrowed(list);
        };
        let find = |place| list.binary_search_by_key(place, |p| p.local_idx()).ok();
        Cow::Owned(places.iter().filter_map(|place| Some(list[find(place)?])).collect())
    }

    /// Whether a top-level positive `ids` filter already resolved to zero live slots in this table.
    #[inline]
    fn is_resolved_empty(&self) -> bool {
        matches!(self.ids.get(), Some(resolved) if matches!(**resolved, ResolvedIds::Empty))
    }

    /// Whether it allows the document at a place in the table it was made for.
    #[inline]
    pub(crate) fn allows(&self, part: &L0Part<'_>, place: u32) -> bool {
        self.filter.is_none_or(|filter| {
            // Most searches are for one customer, and this leaves out most documents of others.
            filter.tenant_id.is_none_or(|wanted| wanted == part.customer_of[place as usize])
                && filter.id_filter.as_deref().is_none_or(|idf| match self.ids.get() {
                    Some(ids) => ids.allows(place),
                    None => self.first_ids(idf, part, place),
                })
                && (!self.has_more || self.passes(filter, part, place))
        })
    }

    /// Looks for the ID of a document in the lists if they are in order, for as many documents as take a
    /// fraction of the time of `resolve_ids`.
    #[inline(never)]
    fn first_ids(&self, idf: &IdFilter, part: &L0Part<'_>, place: u32) -> bool {
        let left = self.first.get().unwrap_or_else(|| {
            let lists = || [&idf.ids, &idf.exclude_ids].into_iter().flatten();
            let count = lists().map(Vec::len).sum::<usize>();
            self.ticks.tick((count / 256) as u32);
            if lists().all(|ids| ids.is_sorted()) {
                (count as u64 / FIRST_IDS) as u32
            } else {
                0
            }
        });
        if left == 0 {
            return self.resolved(part, idf).allows(place);
        }
        self.first.set(Some(left - 1));
        let id = part.docs[place as usize].doc.id;
        let has = |ids: &Vec<u64>| ids.binary_search(&id).is_ok();
        idf.ids.as_ref().is_none_or(has) && !idf.exclude_ids.as_ref().is_some_and(has)
    }

    /// A call of its own, or `allows` gets too large to be inlined into the loops over documents.
    #[inline(never)]
    fn passes(&self, filter: &FilterSpec, part: &L0Part<'_>, place: u32) -> bool {
        // The list of the word had a look, unless there is much to compare for each document.
        if self.steps > 1 {
            self.ticks.tick(self.steps);
        }
        (!self.has_built_in || filter.matches_built_in_without_ids(&part.docs[place as usize].doc))
            && part.own.passes(place, &self.own)
            && self
                .any
                .as_deref()
                .is_none_or(|groups| passes_any_table_filters(groups, part, place))
    }
}

#[inline(never)]
fn build_any_table_filters<'a>(
    part: &L0Part<'_>,
    groups: &'a [Vec<FilterSpec>],
    ticks: &'a Ticks<'a>,
) -> Vec<Vec<TableFilter<'a>>> {
    groups
        .iter()
        .map(|group| group.iter().map(|branch| TableFilter::new(part, branch, ticks)).collect())
        .collect()
}

#[inline(never)]
fn passes_any_table_filters(
    groups: &[Vec<TableFilter<'_>>],
    part: &L0Part<'_>,
    place: u32,
) -> bool {
    groups.iter().all(|group| group.iter().any(|branch| branch.allows(part, place)))
}

/// The different words of a table, each with its stem.
#[derive(Debug, Default)]
struct Surfaces {
    /// Every word behind a zero byte, which is in no word. One look over all of it finds the words that
    /// start with or contain some letters.
    text: String,
    stems: String,
    words: Vec<Surface>,
    /// By the hash that `hash` gives a word.
    numbers: FxHashMap<u64, usize>,
    hash: KeyedState,
    /// The numbers of those that a document writes with accents.
    with_accents: KeyedSet<usize>,
}

#[derive(Debug)]
struct Surface {
    /// Where the word ends in `Surfaces::text`, and its stem in `Surfaces::stems`.
    end: usize,
    stem_end: usize,
    /// The change of the table that brought the word in a title or code, or `LIVE`.
    titled: u32,
    /// The change of the table that brought the word in a heading, or `LIVE`.
    headed: u32,
}

impl Surfaces {
    fn word(&self, n: usize) -> &str {
        let before = n.checked_sub(1).map_or(0, |n| self.words[n].end);
        &self.text[before + 1..self.words[n].end]
    }

    fn stem(&self, n: usize) -> &str {
        let before = n.checked_sub(1).map_or(0, |n| self.words[n].stem_end);
        &self.stems[before..self.words[n].stem_end]
    }

    fn add(&mut self, word: &str, stem: &str, titled: u32, headed: u32, has_accents: bool) {
        let number = number_of(&self.numbers, &self.hash, word, |n| self.word(n));
        if has_accents {
            self.with_accents.insert(number.unwrap_or(self.words.len()));
        }
        match number {
            Ok(n) => {
                self.words[n].titled = self.words[n].titled.min(titled);
                if headed != LIVE {
                    self.words[n].headed = self.words[n].headed.min(headed);
                }
            }
            Err(key) => {
                self.numbers.insert(key, self.words.len());
                self.text.push('\0');
                self.text.push_str(word);
                self.stems.push_str(stem);
                let (end, stem_end) = (self.text.len(), self.stems.len());
                self.words.push(Surface { end, stem_end, titled, headed });
            }
        }
    }

    /// The number of each of the first `seen` words that has `letters`, where a zero byte stands for the
    /// start of a word.
    fn with<'s>(&'s self, letters: &'s str, seen: usize) -> impl Iterator<Item = usize> + 's {
        let finder = memmem::Finder::new(letters);
        let end = seen.checked_sub(1).map_or(0, |last| self.words[last].end);
        let mut from = 0;
        std::iter::from_fn(move || {
            let at = finder.find(&self.text.as_bytes()[from..end])?;
            let n = self.words.partition_point(|w| w.end <= from + at);
            from = self.words[n].end;
            Some(n)
        })
    }

    /// Calls `found` with the stem of each of these words, but for those that were in no field that is searched
    /// after the change `last`.
    fn stems_of(
        &self,
        words: impl Iterator<Item = usize>,
        field_mask: FieldMask,
        last: u32,
        found: &mut impl FnMut(&str),
    ) {
        let is_in = |n: &usize| match field_mask {
            FieldMask::Heading => self.words[*n].headed <= last,
            _ if field_mask.is_title_or_code() => self.words[*n].titled <= last,
            _ => true,
        };
        words.filter(is_in).for_each(|n| found(self.stem(n)));
    }
}

/// One of the tables in memory, held for reading. Outside of it, a document's slot is `base` plus its
/// place in the table.
pub(crate) struct L0Part<'a> {
    pub(crate) base: u32,
    /// What has left the table, if it is the older one.
    left: Option<RwLockReadGuard<'a, Left>>,
    inner: RwLockReadGuard<'a, L0Inner>,
    /// The table has more documents by now if it has got some since.
    seen_docs: u32,
    /// How many of them were live then.
    seen_live: usize,
    /// And how many different words. A later one could have the stem of an earlier document.
    seen_words: usize,
    /// The last change that is seen, of the table for new documents.
    seen_changes: u32,
    /// A document that this change of its own table took, or an earlier one, is gone. All that took one
    /// count in the older table, which changes no more.
    last_gone: u32,
}

impl Deref for L0Part<'_> {
    type Target = L0Inner;

    fn deref(&self) -> &L0Inner {
        &self.inner
    }
}

/// Which documents of a table are live for a search.
struct Live<'a> {
    docs: &'a [L0Doc],
    last_gone: u32,
    left: Option<&'a [u32]>,
    seen_changes: u32,
}

impl Live<'_> {
    #[inline]
    fn has(&self, place: u32) -> bool {
        let at = place as usize;
        self.docs.get(at).is_some_and(|d| d.gone > self.last_gone)
            && self.left.is_none_or(|left| left[at] > self.seen_changes)
    }
}

impl L0Part<'_> {
    fn is_live(&self, place: u32) -> bool {
        self.live().has(place)
    }

    /// For a search that asks about many documents.
    fn live(&self) -> Live<'_> {
        Live {
            docs: &self.docs[..self.seen_docs as usize],
            last_gone: self.last_gone,
            left: self.left.as_ref().map(|left| &*left.places),
            seen_changes: self.seen_changes,
        }
    }

    /// Where the document is that `id` had at the moment of this search.
    fn find(&self, id: u64) -> Option<u32> {
        let mut place = *self.id_to_local.get(&id)?;
        // Later versions come first.
        while place != NONE && place >= self.seen_docs {
            place = self.docs[place as usize].before;
        }
        (place != NONE && self.is_live(place)).then_some(place)
    }

    /// Whether a search may find the document at a place in this table. `filter` is made for it.
    pub(crate) fn allows(&self, place: u32, filter: &TableFilter<'_>) -> bool {
        self.is_live(place) && filter.allows(self, place)
    }

    pub(crate) const fn len(&self) -> usize {
        self.seen_live
    }

    /// How many documents in `plist` are live. Replaced and deleted ones stay in it until a flush.
    fn live_df(&self, plist: &[L0Posting]) -> u32 {
        if self.len() == self.docs.len() {
            return plist.len() as u32;
        }
        let live = self.live();
        plist.iter().filter(|p| live.has(p.local_idx())).count() as u32
    }

    /// How many documents a customer has.
    fn count_of(&self, customer: u32) -> u32 {
        let now = self.left.as_ref().map_or(self.changes, |left| left.changes);
        if now != self.seen_changes {
            // Something was written since this search began.
            let theirs =
                (0..self.seen_docs).zip(&self.customer_of).filter(|(_, c)| **c == customer);
            return theirs.filter(|&(place, _)| self.is_live(place)).count() as u32;
        }
        let gone = self.left.as_ref().and_then(|left| left.customers.get(&customer));
        self.customers.get(&customer).map_or(0, |n| n - gone.unwrap_or(&0))
    }

    /// Whether a search leaves out the document at each place. Empty when it leaves out none.
    fn excluded(&self, exclude: L0Exclude<'_>) -> Vec<bool> {
        let is_all_but = matches!(exclude, L0Exclude::AllBut(_));
        let mut out = if is_all_but { vec![true; self.docs.len()] } else { Vec::new() };
        let mut add = |place: u32| {
            if out.is_empty() {
                out.resize(self.docs.len(), false);
            }
            if let Some(excluded) = out.get_mut(place as usize) {
                *excluded = !is_all_but;
            }
        };
        match exclude {
            L0Exclude::Slots(slots) | L0Exclude::AllBut(slots) => {
                slots.iter().filter_map(|slot| slot.checked_sub(self.base)).for_each(add);
            }
            L0Exclude::Stems(stems) => {
                let lists = stems.iter().filter_map(|st| self.postings.get(st));
                lists.flatten().for_each(|p| add(p.local_idx()));
            }
        }
        out
    }
}

/// The tables in memory at one moment, the older one first.
pub(crate) struct L0Parts<'a>([Option<L0Part<'a>>; 2]);

impl<'a> L0Parts<'a> {
    pub(crate) fn iter(&self) -> impl Iterator<Item = &L0Part<'a>> {
        let parts: &[_] = if crate::HAS_MEMORY { &self.0 } else { &[] };
        parts.iter().flatten()
    }

    /// The table that has a slot, and the place there.
    pub(crate) fn at(&self, slot: u32) -> Option<(&L0Part<'a>, usize)> {
        let part = self.iter().filter(|p| p.base <= slot).last()?;
        let place = (slot - part.base) as usize;
        (place < part.docs.len()).then_some((part, place))
    }

    /// Where the document in a slot goes among those with equal scores.
    pub(crate) fn canonical_key(&self, slot: u32) -> Option<CanonicalKey> {
        self.at(slot).map(|(part, place)| part.canonical_key(place as u32))
    }

    /// Each table that has some of `slots`, and their places there.
    pub(crate) fn places_of<'s>(
        &'s self,
        slots: &'s [u32],
    ) -> impl Iterator<Item = (&'s L0Part<'a>, Vec<u32>)> + use<'s, 'a> {
        self.iter().enumerate().filter_map(move |(at, part)| {
            let end = self.iter().nth(at + 1).map_or(u32::MAX, |next| next.base);
            let is_here = |slot: &&u32| (part.base..end).contains(slot);
            let mut places = Vec::with_capacity(slots.len());
            places.extend(slots.iter().filter(is_here).map(|slot| slot - part.base));
            (!places.is_empty()).then_some((part, places))
        })
    }

    /// How many live documents have `stem`.
    fn live_df(&self, stem: &str) -> u32 {
        self.iter().map(|p| p.postings.get(stem).map_or(0, |list| p.live_df(list))).sum()
    }

    /// Whether any live document allowed by `filter` has `stem` in `field_mask`, reusing one
    /// lazily prepared `TableFilter` per L0 part across probes.
    fn has_live_in_field_with<'f>(
        &self,
        stem: &str,
        field_mask: FieldMask,
        filter: &'f FilterSpec,
        filtered: bool,
        filters: &mut [Option<TableFilter<'f>>; 2],
        ticks: &'f Ticks<'f>,
    ) -> bool {
        for (slot, part) in self.0.iter().enumerate() {
            let Some(part) = part.as_ref() else { continue };
            let Some(plist) = part.postings.get(stem) else { continue };
            if filtered && filters[slot].as_ref().is_some_and(TableFilter::is_resolved_empty) {
                continue;
            }
            let all_live = part.len() == part.docs.len();
            let live = (!all_live).then(|| part.live());
            for (i, p) in plist.iter().enumerate() {
                ticks.turn(i);
                let place = p.local_idx();
                if let Some(ref live) = live {
                    if !live.has(place) {
                        continue;
                    }
                }
                if filtered {
                    let tf =
                        filters[slot].get_or_insert_with(|| TableFilter::new(part, filter, ticks));
                    if !tf.allows(part, place) {
                        if tf.is_resolved_empty() {
                            break;
                        }
                        continue;
                    }
                }
                let tf = p.packed_tf();
                let matched = match field_mask {
                    FieldMask::All => true,
                    FieldMask::TitleAndCode => tf & 1 != 0,
                    FieldMask::Title => tf & 2 != 0,
                    FieldMask::Heading => tf & 4 != 0,
                    FieldMask::Code => {
                        tf & 1 != 0 && part.positions_of(p).iter().any(|&pos| field_mask.has(pos))
                    }
                    FieldMask::Body => {
                        tf & 5 == 0 || part.positions_of(p).iter().any(|&pos| field_mask.has(pos))
                    }
                };
                if matched {
                    return true;
                }
            }
        }
        false
    }
}

/// Which documents in memory a search leaves out.
#[derive(Debug, Clone, Copy)]
pub enum L0Exclude<'a> {
    /// Those with any of these stems.
    Stems(&'a [String]),
    /// Those in these slots, found before with `slots_with_any`, for many searches in a row.
    Slots(&'a FxHashSet<u32>),
    /// All but those in these slots.
    AllBut(&'a FxHashSet<u32>),
}

/// Bytes of the log that are read while writes wait.
const READ_AT_ONCE: usize = 1 << 20;

/// The file of the write-ahead log, whose position is always its end.
struct Wal {
    file: File,
    len: u64,
    /// A failed append could not be undone, so the end of the file is unknown, or a part of it is lost.
    damaged: bool,
    place: Place,
}

/// What a log is to the index.
enum Place {
    /// It is to become the log.
    Next,
    /// The log, at this path.
    Current(PathBuf),
    /// Another log has its place now, and everything in this one is on disk elsewhere.
    Replaced,
    /// The index was closed, and there may be another one at its path.
    Closed,
}

impl Wal {
    /// Hands whole writes to the operating system, or leaves the file as it was.
    fn append(&mut self, frames: &[u8]) -> std::io::Result<()> {
        if self.damaged {
            return Err(std::io::Error::other(
                "the write-ahead log is damaged after an error of the disk; reopen the index",
            ));
        }
        #[cfg(test)]
        crate::maintenance::tests::fail_this_write()?;
        if let Err(e) = self.file.write_all(frames) {
            let undone = self
                .file
                .set_len(self.len)
                .and_then(|()| self.file.seek(SeekFrom::Start(self.len)));
            self.damaged = undone.is_err();
            return Err(e);
        }
        self.len += frames.len() as u64;
        Ok(())
    }

    /// Fills `buf` from `at` on.
    fn read(&mut self, at: u64, buf: &mut [u8]) -> std::io::Result<()> {
        let read = self.file.seek(SeekFrom::Start(at)).and_then(|_| self.file.read_exact(buf));
        // The next write goes on at the end.
        let back = self.file.seek(SeekFrom::Start(self.len));
        self.damaged |= back.is_err();
        read.and(back.map(drop))
    }
}

/// Adds a frame whose payload is what `write` appends.
fn push_wal_frame(
    out: &mut Vec<u8>,
    tag: u8,
    write: impl FnOnce(&mut Vec<u8>) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let start = out.len();
    out.extend_from_slice(&[0; WAL_FRAME_HEAD - 1]);
    out.push(tag);
    write(out)?;
    let (head, sum) = out[start..].split_at_mut(WAL_FRAME_HEAD - 1);
    let len = u32::try_from(sum.len() - 1).map_err(|_| {
        let why = "a document has more than 4 GiB of text";
        std::io::Error::new(std::io::ErrorKind::InvalidInput, why)
    })?;
    head[..4].copy_from_slice(&len.to_le_bytes());
    head[4..].copy_from_slice(&crc32fast::hash(sum).to_le_bytes());
    Ok(())
}

/// The frames of deletes, and the changes. `last` is `WAL_MORE` when more follows in the same write.
fn deletes(ids: &[u64], last: u8) -> std::io::Result<(Vec<u8>, Prepared)> {
    let mut frames = Vec::with_capacity(ids.len() * (WAL_FRAME_HEAD + 8));
    for (n, id) in ids.iter().enumerate() {
        let more = if n + 1 < ids.len() { WAL_MORE } else { last };
        push_wal_frame(&mut frames, WAL_TAG_DELETE | more, |out| {
            out.extend_from_slice(&id.to_le_bytes());
            Ok(())
        })?;
    }
    let changes = ids.iter().map(|&id| Change::Delete(id)).collect();
    Ok((frames, Prepared { changes, words: Words::default(), own: Table::default() }))
}

/// Reads WAL bytes `from..upto`, or up to the end of a shorter file.
pub(crate) fn read_wal(path: &Path, from: u64, upto: u64) -> std::io::Result<Vec<u8>> {
    let mut raw = Vec::new();
    match crate::own_file::open_read_regular(path) {
        Ok(mut f) => {
            f.seek(SeekFrom::Start(from))?;
            f.take(upto.saturating_sub(from)).read_to_end(&mut raw)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(raw)
}

/// The write-ahead log that both tables in memory write to, or none in a reader.
#[derive(Default)]
pub(crate) struct WalLog {
    /// Held from the append until the change is in memory, so both take changes in the same order.
    wal: Mutex<Option<Wal>>,
    /// Bytes handed to the operating system.
    written: AtomicU64,
    /// Held during the disk sync, so callers that arrive meanwhile share the next one.
    synced: Mutex<OnDisk>,
}

/// What is known to be on disk of a log.
#[derive(Default)]
struct OnDisk {
    /// A second handle on the file, so waiting for the disk needs no lock a write uses.
    file: Option<File>,
    bytes: u64,
    /// A sync of the file failed, or may have failed before the index was opened. The system may have
    /// dropped what it could not write, and would say of the next sync that it worked. So the log has to
    /// be written to a new file.
    needs_new_file: bool,
}

/// The log while it is written to a new file.
pub(crate) const LOG_AGAIN: &str = "l0.wal.again.tmp";

impl WalLog {
    /// The log of an index. It goes on after the first `len` bytes of `path`, and drops what follows them.
    /// Nothing tells whether those are on disk, as a disk that failed may have taken no note of it either.
    pub(crate) fn open(path: &Path, len: u64) -> std::io::Result<Self> {
        let had = std::fs::metadata(path).map_or(0, |file| file.len());
        let mut log = Self::create(path, len)?;
        say_cut(path, had.saturating_sub(len));
        log.synced.get_mut().needs_new_file = len > 0;
        log.wal.get_mut().iter_mut().for_each(|w| w.place = Place::Current(path.to_owned()));
        Ok(log)
    }

    /// The same for a log that is not in its place yet.
    pub(crate) fn create(path: &Path, len: u64) -> std::io::Result<Self> {
        let mut f = own_file::open_or_create(path)?;
        if f.metadata()?.len() > len {
            // Truncate torn trailing bytes so subsequent writes remain readable after restart.
            f.set_len(len)?;
        }
        f.seek(SeekFrom::Start(len))?;
        Ok(Self {
            written: AtomicU64::new(len),
            synced: Mutex::new(OnDisk { file: Some(f.try_clone()?), ..OnDisk::default() }),
            wal: Mutex::new(Some(Wal { file: f, len, damaged: false, place: Place::Next })),
        })
    }

    fn append(&self, wal: &mut Option<Wal>, frames: &[u8]) -> std::io::Result<u64> {
        let Some(w) = wal.as_mut() else {
            return Ok(0);
        };
        w.append(frames)?;
        self.written.store(w.len, Ordering::Release);
        Ok(w.len)
    }

    /// Appends whole writes copied from another log, and returns the new length.
    pub(crate) fn copy(&self, frames: &[u8]) -> std::io::Result<u64> {
        if whole_writes(frames) != frames.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the write-ahead log is damaged",
            ));
        }
        self.append(&mut self.wal.lock(), frames)
    }

    /// Bytes `from..upto` of this log, wherever its file is by now. Writes wait only for a part of it.
    fn read(&self, from: u64, upto: u64) -> std::io::Result<Vec<u8>> {
        let mut raw = vec![0; (upto - from) as usize];
        for (i, part) in raw.chunks_mut(READ_AT_ONCE).enumerate() {
            if let Some(w) = self.wal.lock().as_mut() {
                w.read(from + (i * READ_AT_ONCE) as u64, part)?;
            }
        }
        Ok(raw)
    }

    /// Returns once every write that finished before the call is on disk. Searches and writes go on
    /// meanwhile, and callers that arrive together share one disk sync.
    pub(crate) fn sync(&self) -> std::io::Result<()> {
        let wanted = self.written.load(Ordering::Acquire);
        let mut synced = self.synced.lock();
        let Some(file) = synced.file.as_ref().filter(|_| synced.bytes < wanted) else {
            return Ok(());
        };
        if !synced.needs_new_file {
            let upto = self.written.load(Ordering::Acquire);
            match sync_log(file) {
                Ok(()) => {
                    synced.bytes = upto;
                    return Ok(());
                }
                Err(e) => {
                    synced.needs_new_file = true;
                    if let Some(Place::Current(place)) = self.wal.lock().as_ref().map(|w| &w.place)
                    {
                        crate::log!(
                            "talonsearch: the disk could not save {}: {e}; writing it again to a new file",
                            place.display()
                        );
                    }
                }
            }
        }
        self.write_again(&mut synced).map_err(|e| {
            let why = format!(
                "the disk could not save the log of the index: {e}. What was written since the last save that worked is still found, but a power loss would take it. The next save tries again; check the disk and its free space"
            );
            std::io::Error::new(e.kind(), why)
        })
    }

    /// Writes the log to a new file, from what the system still has of it in memory, and puts that in its
    /// place. Offsets stay the same, so live readers notice nothing. Writes wait meanwhile.
    fn write_again(&self, synced: &mut OnDisk) -> std::io::Result<()> {
        let mut wal = self.wal.lock();
        let Some(w) = wal.as_mut() else {
            return Ok(());
        };
        let place = match &w.place {
            Place::Current(place) => place.clone(),
            Place::Replaced => return Ok(()),
            Place::Next => {
                return Err(std::io::Error::other("an earlier sync of a new log failed"))
            }
            Place::Closed => return Err(std::io::Error::other("this index was closed or deleted")),
        };
        let mut raw = vec![0; w.len as usize];
        let is_whole = match w.read(0, &mut raw) {
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => false,
            read => read.map(|()| whole_writes(&raw) == raw.len())?,
        };
        if !is_whole {
            // Whatever can be read is there again once the index is opened.
            w.damaged = true;
            return Err(std::io::Error::other(
                "a part of it is lost already; reopen the index, and write again what is missing",
            ));
        }
        let new = place.with_file_name(LOG_AGAIN);
        let written = (|| -> std::io::Result<(File, File)> {
            let mut file = own_file::create_anew(&new)?;
            file.write_all(&raw)?;
            sync_log(&file)?;
            let second = file.try_clone()?;
            std::fs::rename(&new, &place)?;
            Ok((file, second))
        })();
        let (file, second) = written.inspect_err(|_| {
            let _ = std::fs::remove_file(&new);
        })?;
        // Also when the sync of the directory fails: the old file has no name any more.
        (w.file, synced.file) = (file, Some(second));
        let dir = place.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
        crate::sync_dir(dir)?;
        (synced.bytes, synced.needs_new_file) = (w.len, false);
        Ok(())
    }

    /// Lets nothing put a file in the place of the log any more. Returns once that is so.
    fn close(&self) {
        if let Some(w) = self.wal.lock().as_mut() {
            w.place = Place::Closed;
        }
    }

    /// Puts this log, which is on disk under another name, in the place of `old`.
    pub(crate) fn replace(
        &self,
        old: &Self,
        rename: impl FnOnce(&Path) -> std::io::Result<()>,
        place: &Path,
    ) -> std::io::Result<()> {
        // Held until the end, so that `old` is not written again over this one.
        let mut old = old.wal.lock();
        rename(place)?;
        if let Some(old) = old.as_mut() {
            old.place = Place::Replaced;
        }
        if let Some(new) = self.wal.lock().as_mut() {
            new.place = Place::Current(place.to_owned());
        }
        Ok(())
    }
}

/// Says that a log is used without its last `bytes`, if there are any.
pub(crate) fn say_cut(log: &Path, bytes: u64) {
    if bytes > 0 {
        crate::log!(
            "talonsearch: the last {bytes} bytes of {} are left out: a write that was not finished, or not on the disk yet, when the program or the computer stopped",
            log.display()
        );
    }
}

/// Waits until the log is on disk.
fn sync_log(file: &File) -> std::io::Result<()> {
    #[cfg(test)]
    crate::maintenance::tests::fail_this_fsync(file)?;
    file.sync_data()
}

#[cfg(test)]
thread_local! {
    /// Runs on this thread after each step in which a reader takes up many frames.
    static BETWEEN_STEPS: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn between_steps(run: Option<Box<dyn Fn()>>) {
    BETWEEN_STEPS.set(run);
}

/// Documents in memory and their words.
pub(crate) struct L0Table {
    /// Average field lengths that word counts here are scaled by. They stay the same for as long as
    /// the table has documents.
    avgdl: RwLock<[f32; 4]>,
    inner: RwLock<L0Inner>,
}

impl L0Table {
    fn new(avgdl: [f32; 4]) -> Self {
        Self { avgdl: RwLock::new(avgdl), inner: RwLock::new(L0Inner::default()) }
    }

    /// How many documents came in, and the lengths of their fields added up.
    pub(crate) fn lengths(&self) -> (usize, [u64; 4]) {
        let inner = self.inner.read();
        (inner.docs.len(), inner.lengths)
    }

    pub(crate) fn live_docs(&self) -> Vec<Arc<DocInput>> {
        let inner = self.inner.read();
        inner.docs.iter().filter(|d| d.gone == LIVE).map(|d| Arc::clone(&d.doc)).collect()
    }
}

/// The table that a flush is moving to a segment. It does not change any more, because searches that
/// began before the flush read it without the table for new documents.
pub(crate) struct Older {
    pub(crate) table: Arc<L0Table>,
    left: RwLock<Left>,
    /// How many documents it has.
    docs: u32,
    /// How many of them were live when the flush began.
    live: usize,
    /// How many different words it has.
    words: usize,
    /// How long the log was when the last document came in.
    pub(crate) wal_end: u64,
}

/// The documents of a table that were deleted, or replaced by one in the next table, since a flush
/// began. On a cache line of its own, as `L0Inner`.
#[repr(align(128))]
struct Left {
    /// For the document at each place, the change of the next table that did it, or `LIVE`.
    places: Vec<u32>,
    count: usize,
    /// The last change of the next table that this has.
    changes: u32,
    /// How many of each customer.
    customers: KeyedMap<u32, u32>,
}

impl Left {
    fn add(&mut self, table: &L0Inner, id: u64) {
        let Some(&place) = table.id_to_local.get(&id) else {
            return;
        };
        if table.docs[place as usize].gone == LIVE && self.places[place as usize] == LIVE {
            self.places[place as usize] = self.changes;
            self.count += 1;
            let customer = table.docs[place as usize].doc.tenant_id;
            *self.customers.entry(customer).or_default() += 1;
        }
    }
}

impl Older {
    /// The IDs of the documents that have left.
    pub(crate) fn gone(&self) -> Vec<u64> {
        let left = self.left.read();
        let table = self.table.inner.read();
        let docs = table.docs.iter().zip(&left.places);
        docs.filter(|(_, left)| **left != LIVE).map(|(d, _)| d.doc.id).collect()
    }
}

/// The documents in memory and their log.
///
/// New ones go into `fresh`. A flush first puts an empty table there and moves the one before it, so
/// that writes go on meanwhile and nothing is kept twice. Locks are taken in the order `Older::left`,
/// older table, fresh table. Nothing holds one while it waits for the disk.
///
/// This is the memory at one moment: `newest` gives it with what was written since. A search takes
/// many steps, and writes go on between them. It finds what there was when it began.
pub struct L0Memtable {
    fresh: Arc<L0Table>,
    older: Option<Arc<Older>>,
    wal: Arc<WalLog>,
    seen: Seen,
}

/// How much of the tables belongs to a moment.
#[derive(Clone, Copy, Default)]
struct Seen {
    /// The last change of the table for new documents, how many documents it had then, and how many of
    /// them were live.
    changes: u32,
    docs: u32,
    live: usize,
    /// How many different words that table had.
    words: usize,
    /// How many had left the older table.
    left: usize,
}

impl fmt::Debug for L0Memtable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("L0Memtable").field("count", &self.len()).finish_non_exhaustive()
    }
}

/// The tag and content of the frame that `raw` starts with, if it is whole and undamaged.
fn first_frame(raw: &[u8]) -> Option<(u8, &[u8])> {
    let head = raw.get(..WAL_FRAME_HEAD)?;
    let len = u32::from_le_bytes(head[..4].try_into().ok()?) as usize;
    let crc = u32::from_le_bytes(head[4..8].try_into().ok()?);
    let payload = raw[WAL_FRAME_HEAD..].get(..len)?;
    let mut h = Crc32::new();
    h.update(&head[8..]);
    h.update(payload);
    (h.finalize() == crc).then_some((head[8], payload))
}

/// The tags and contents of the frames of all whole, undamaged writes at the start of a WAL, and how
/// many bytes they take.
fn frames_of_writes(raw: &[u8]) -> (Vec<(u8, &[u8])>, usize) {
    let (mut frames, mut at) = (Vec::new(), 0);
    let mut whole = (0, 0);
    while let Some((tag, payload)) = first_frame(&raw[at..]) {
        let kind = tag & !WAL_MORE;
        if !matches!(kind, WAL_TAG_UPSERT | WAL_TAG_UPSERT_EXT | WAL_TAG_DELETE) {
            break;
        }
        frames.push((kind, payload));
        at += WAL_FRAME_HEAD + payload.len();
        if tag == kind {
            whole = (frames.len(), at);
        }
    }
    frames.truncate(whole.0);
    (frames, whole.1)
}

/// What a WAL says of the documents that it names, for `StoredDocs`.
#[derive(Default)]
pub(crate) struct Logged {
    /// The last version of each, or `None` for a deleted one.
    pub(crate) docs: KeyedMap<u64, Option<DocInput>>,
    /// What cannot be read.
    pub(crate) problems: Vec<String>,
}

/// Reads all whole writes in `raw`, also those behind a damaged one, where a search stops. Of the first
/// `sure` bytes, nothing may be missing. Without that number, a broken end is a problem too: it is a write
/// that was stopped halfway, which is no loss, or it was whole once.
pub(crate) fn read_logged(raw: &[u8], sure: Option<u64>) -> Logged {
    let mut out = Logged::default();
    // A bad length can make many candidate frames cover the same bytes. Spend at most
    // four passes on their checksums. Short frames still cost constant work per byte.
    let mut left = raw.len().saturating_mul(4);
    let (mut at, mut write) = (0, Vec::new());
    while at < raw.len() {
        let mut next = raw[at..].first_chunk::<4>().map_or(usize::MAX, |len| {
            (at + WAL_FRAME_HEAD).saturating_add(u32::from_le_bytes(*len) as usize)
        });
        let change = first_frame(&raw[at..]).and_then(|(tag, payload)| {
            let change = match tag & !WAL_MORE {
                WAL_TAG_DELETE => (u64::from_le_bytes(payload.try_into().ok()?), None),
                kind @ (WAL_TAG_UPSERT | WAL_TAG_UPSERT_EXT) => {
                    let doc = decode_wal_doc(kind, payload)?;
                    (doc.id, Some(doc))
                }
                _ => return None,
            };
            Some((change, tag & WAL_MORE == 0))
        });
        if let Some((change, is_last)) = change {
            write.push(change);
            if is_last {
                out.docs.extend(write.drain(..));
            }
        } else {
            let mut skipped = false;
            let mut check = |rest: &[u8]| {
                let Some(head) = rest.first_chunk::<4>() else { return false };
                let len = u32::from_le_bytes(*head) as usize;
                if len > rest.len().saturating_sub(WAL_FRAME_HEAD) {
                    return false;
                }
                if len > 64 {
                    let Some(room) = left.checked_sub(len) else {
                        skipped = true;
                        return false;
                    };
                    left = room;
                }
                first_frame(rest).is_some()
            };
            if !raw.get(next..).is_some_and(&mut check) {
                // Its length can be what is wrong.
                next = change_after(raw, at, &mut check).unwrap_or(usize::MAX);
            }
            if skipped {
                out.problems
                    .push("too many overlapping changes in l0.wal to check them all".into());
            }
            let goes_on = next != usize::MAX;
            // A write that was stopped halfway is no loss, as nobody was told that it was there.
            if !goes_on && sure.is_none_or(|sure| at as u64 >= sure) {
                break;
            }
            // What came before it was there, also of the same write.
            out.docs.extend(write.drain(..));
            let of = raw.get(at + WAL_FRAME_HEAD..next.min(raw.len())).and_then(id_in);
            let of = of.map_or(String::new(), |id| format!(", probably of document {id},"));
            let rest = if goes_on { "" } else { ", and so are all after it" };
            out.problems.push(format!(
                "the change at byte {at} of l0.wal{of} is damaged{rest}; a document that it wrote is missing here, or is the version before"
            ));
            if !goes_on {
                return out;
            }
        }
        at = next;
    }
    let Some(sure) = sure else {
        if at < raw.len() || !write.is_empty() {
            out.docs.extend(write);
            out.problems.push(format!(
                "l0.wal ends at byte {} in the middle of a write or is damaged there, and it cannot be told which, as `state.shm` does not say how much of it was there; it is no loss if the program was stopped while it wrote, and otherwise the last documents are missing here, or are the version before",
                at.min(raw.len())
            ));
        }
        return out;
    };
    if (raw.len() as u64) < sure {
        out.docs.extend(write);
        out.problems.push(format!(
            "the end of l0.wal is gone, which had {sure} bytes and has {}; so documents are missing here, or are the version before",
            raw.len()
        ));
    }
    out
}

/// Where the next whole change begins behind the damaged one at `at`.
fn change_after(raw: &[u8], at: usize, mut check: impl FnMut(&[u8]) -> bool) -> Option<usize> {
    let mut is_change = |rest: &[u8]| {
        let (Some(len), Some(tag)) = (rest.first_chunk::<4>(), rest.get(WAL_FRAME_HEAD - 1)) else {
            return false;
        };
        // Looked at before the checksum, which would take long at every byte.
        let may_be = match tag & !WAL_MORE {
            WAL_TAG_DELETE => u32::from_le_bytes(*len) == 8,
            WAL_TAG_UPSERT | WAL_TAG_UPSERT_EXT => rest.get(WAL_FRAME_HEAD) == Some(&b'{'),
            _ => false,
        };
        may_be && check(rest)
    };
    (at + 1..raw.len()).find(|&next| is_change(&raw[next..]))
}

/// The ID in what is left of a document in the WAL.
fn id_in(payload: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(payload);
    if let Some((_, key)) = text.rsplit_once("\"key\":\"") {
        return key.split_once('"').map(|(key, _)| format!("\"{key}\""));
    }
    let (_, id) = text.split_once("\"id\":")?;
    let id: String = id.chars().take_while(char::is_ascii_digit).collect();
    (!id.is_empty()).then_some(id)
}

/// How many bytes the whole, undamaged writes at the start of a WAL take.
pub(crate) fn whole_writes(raw: &[u8]) -> usize {
    frames_of_writes(raw).1
}

impl L0Memtable {
    pub(crate) fn empty(avgdl: [f32; 4]) -> Self {
        Self::with_log(avgdl, WalLog::default())
    }

    pub(crate) fn with_log(avgdl: [f32; 4], log: WalLog) -> Self {
        Self {
            fresh: Arc::new(L0Table::new(avgdl)),
            older: None,
            wal: Arc::new(log),
            seen: Seen::default(),
        }
    }

    /// The memory as it is now.
    pub(crate) fn newest(&self) -> Self {
        let left = self.older.as_ref().map_or(0, |o| o.left.read().count);
        let table = self.fresh.inner.read();
        let seen = Seen {
            changes: table.changes,
            docs: table.docs.len() as u32,
            live: table.live,
            words: table.surfaces.words.len(),
            left,
        };
        drop(table);
        let (fresh, wal) = (Arc::clone(&self.fresh), Arc::clone(&self.wal));
        Self { fresh, older: self.older.clone(), wal, seen }
    }

    pub(crate) const fn older(&self) -> Option<&Arc<Older>> {
        self.older.as_ref()
    }

    /// The table that takes new documents.
    pub(crate) const fn fresh(&self) -> &Arc<L0Table> {
        &self.fresh
    }

    /// The same documents, with an empty table for new ones. `wal_end` is the length of the log. The
    /// caller keeps writes away, and there is no older table yet.
    pub(crate) fn split(&self, wal_end: u64, avgdl: [f32; 4]) -> Self {
        debug_assert!(self.older.is_none(), "two flushes at once");
        let table = Arc::clone(&self.fresh);
        let docs = self.seen.docs;
        let places = vec![LIVE; docs as usize];
        let left = Left { places, count: 0, changes: 0, customers: KeyedMap::default() };
        Self {
            fresh: Arc::new(L0Table::new(avgdl)),
            older: Some(Arc::new(Older {
                table,
                left: RwLock::new(left),
                docs,
                live: self.seen.live,
                words: self.seen.words,
                wal_end,
            })),
            wal: Arc::clone(&self.wal),
            seen: Seen::default(),
        }
    }

    /// Only what came in since `split`, with a log that has only that.
    pub(crate) fn without_older(&self, log: WalLog) -> Self {
        Self { fresh: Arc::clone(&self.fresh), older: None, wal: Arc::new(log), seen: self.seen }
    }

    /// Open or create an L0 memtable. When `writable` is `false`, replays any existing WAL
    /// without opening a write handle (used by `read_only_live` shared-index readers). Bytes from
    /// `wal_upto` on are ignored.
    pub fn open_with_mode(
        wal_path: Option<&Path>,
        writable: bool,
        wal_upto: u64,
        schema: &IndexSchema,
        avgdl: [f32; 4],
    ) -> std::io::Result<(Self, KeyedSet<u64>, u64)> {
        let mut ids = Vec::new();
        let mut mem = Self::empty(avgdl);

        let mut committed_offset = 0u64;
        if let Some(p) = wal_path {
            let raw = read_wal(p, 0, wal_upto)?;
            committed_offset = mem.apply_frames(&raw, schema, &mut ids) as u64;
            if writable {
                mem.wal = Arc::new(WalLog::open(p, committed_offset)?);
            }
        }

        Ok((mem.newest(), ids.into_iter().collect(), committed_offset))
    }

    /// Applies the whole, undamaged writes at the start of `raw`, adds the document IDs they name
    /// to `ids` and returns how many bytes they take. `newest` has them.
    pub(crate) fn apply_frames(
        &self,
        raw: &[u8],
        schema: &IndexSchema,
        ids: &mut Vec<u64>,
    ) -> usize {
        let avgdl = self.avgdl();
        let prepare = |frames: &[(u8, &[u8])]| {
            let bytes = frames.iter().map(|(_, payload)| payload.len()).sum();
            let mut group = Group::new(schema, avgdl, bytes);
            for &(tag, payload) in frames {
                if tag != WAL_TAG_DELETE {
                    if let Some(doc) = decode_wal_doc(tag, payload) {
                        // It was read when the log took it.
                        let _ = group.add(doc);
                    }
                } else if let Ok(id) = payload.try_into() {
                    group.changes.push(Change::Delete(u64::from_le_bytes(id)));
                }
            }
            group.finish()
        };
        let (frames, len) = frames_of_writes(raw);
        let mut apply = |group| {
            self.apply_changes(vec![group], |id| ids.push(id));
            #[cfg(test)]
            BETWEEN_STEPS.with_borrow(|run| run.iter().for_each(|run| run()));
        };
        let size = group_size(frames.len());
        let helpers = (crate::default_threads() / 2).min(frames.len() / 64).min(8);
        // Not on the shared pool. The caller holds a lock that searches on its threads may wait for, and
        // while it waited for the pool, it could take up such a search itself.
        std::thread::scope(|s| {
            // Each helper prepares every so many-th group, a few ahead of what is applied.
            let start = |first| {
                let (send, prepared) = mpsc::sync_channel(4);
                let mine = frames.chunks(size).skip(first).step_by(helpers);
                let work = move || {
                    for group in mine {
                        if send.send(prepare(group)).is_err() {
                            break;
                        }
                    }
                };
                std::thread::Builder::new().spawn_scoped(s, work).is_ok().then_some(prepared)
            };
            let started: Vec<_> = (0..helpers).map(start).collect();
            for (n, group) in frames.chunks(size).enumerate() {
                let helper = started.get(n % helpers.max(1)).and_then(Option::as_ref);
                // By itself when there was no thread for it.
                apply(helper.and_then(|h| h.recv().ok()).unwrap_or_else(|| prepare(group)));
            }
        });
        len
    }

    /// In this order, as one change, which only `newest` has.
    fn apply_changes(&self, groups: Vec<Prepared>, mut on_id: impl FnMut(u64)) {
        let mut older = self.older.as_ref().map(|o| (o.left.write(), o.table.inner.read()));
        let mut fresh = self.fresh.inner.write();
        fresh.changes += 1;
        if let Some((left, _)) = &mut older {
            left.changes = fresh.changes;
        }
        let mut new = Vec::with_capacity(groups.len());
        for Prepared { changes, words, own } in groups {
            fresh.own.append(&own);
            let mut places = Vec::with_capacity(changes.len());
            for change in changes {
                let id = match change {
                    Change::Upsert(doc, lengths) => {
                        let id = doc.id;
                        places.push(add_doc(&mut fresh, doc, lengths));
                        id
                    }
                    Change::Delete(id) => {
                        if let Some(&slot) = fresh.id_to_local.get(&id) {
                            fresh.retire(slot);
                        }
                        id
                    }
                };
                on_id(id);
                if let Some((left, table)) = &mut older {
                    left.add(table, id);
                }
            }
            new.push((places, words));
        }
        add_words(&mut fresh, &new);
    }

    /// The averages that new documents get.
    pub(crate) fn avgdl(&self) -> [f32; 4] {
        *self.fresh.avgdl.read()
    }

    /// The averages of the document in a slot.
    pub(crate) fn avgdl_at(&self, slot: u32) -> [f32; 4] {
        let in_older = self.older.as_ref().filter(|o| slot < o.docs);
        *in_older.map_or(&self.fresh, |o| &o.table).avgdl.read()
    }

    /// The averages of the documents that the log starts with.
    pub(crate) fn wal_avgdl(&self) -> [f32; 4] {
        *self.older.as_ref().map_or(&self.fresh, |o| &o.table).avgdl.read()
    }

    /// Only while the WAL is empty.
    pub(crate) fn set_avgdl(&self, avgdl: [f32; 4]) {
        *self.fresh.avgdl.write() = avgdl;
    }

    fn tables(&self) -> impl Iterator<Item = &L0Table> {
        let fresh = crate::HAS_MEMORY.then_some(&*self.fresh);
        self.older.iter().filter(|_| crate::HAS_MEMORY).map(|o| &*o.table).chain(fresh)
    }

    /// Everything in memory at one moment, for as long as no write needs it.
    pub(crate) fn read(&self) -> L0Parts<'_> {
        let seen = self.seen;
        let older = self.older.as_ref().map(|o| L0Part {
            base: 0,
            left: Some(o.left.read()),
            inner: o.table.inner.read(),
            seen_docs: o.docs,
            seen_live: o.live - seen.left,
            seen_words: o.words,
            seen_changes: seen.changes,
            last_gone: LIVE - 1,
        });
        let fresh = L0Part {
            base: self.older.as_ref().map_or(0, |o| o.docs),
            left: None,
            inner: self.fresh.inner.read(),
            seen_docs: seen.docs,
            seen_live: seen.live,
            seen_words: seen.words,
            seen_changes: seen.changes,
            last_gone: seen.changes,
        };
        L0Parts([older, Some(fresh)])
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn len(&self) -> usize {
        if !crate::HAS_MEMORY {
            return 0;
        }
        self.seen.live + self.older.as_ref().map_or(0, |o| o.live - self.seen.left)
    }

    /// Total allocated slots (live + overwritten dead slots) in L0, used to bound memtable bloat
    /// under repeated hot-key updates.
    #[inline]
    pub fn total_slots(&self) -> usize {
        self.tables().map(|t| t.inner.read().docs.len()).sum()
    }

    #[inline]
    pub fn term_df(&self, stem: &str) -> u32 {
        if self.is_empty() {
            return 0;
        }
        self.read().live_df(stem)
    }

    /// How many documents a customer has here, and how many of them have each stem.
    pub(crate) fn customer_counts<S: AsRef<str>>(
        &self,
        customer: u32,
        stems: &[S],
        clock: &Clock,
    ) -> (u32, Vec<u32>) {
        let none = || (0, vec![0; stems.len()]);
        if self.is_empty() {
            return none();
        }
        let (mut all, mut with) = none();
        let ticks = Ticks::new(clock);
        for part in self.read().iter() {
            let here = part.count_of(customer);
            if here == 0 {
                continue;
            }
            all += here;
            let theirs = |p: &&L0Posting| {
                part.customer_of[p.local_idx() as usize] == customer && part.is_live(p.local_idx())
            };
            for (n, stem) in with.iter_mut().zip(stems) {
                let list = part.postings.get(stem.as_ref()).map_or(&[][..], Vec::as_slice);
                ticks.tick_list(list.len() as u32);
                *n += list.iter().filter(theirs).count() as u32;
            }
        }
        (all, with)
    }

    /// Returns once every write that finished before the call is on disk.
    pub fn sync_wal(&self) -> std::io::Result<()> {
        self.wal.sync()
    }

    /// Has to be called before the directory of the index can go.
    pub(crate) fn close_log(&self) {
        self.wal.close();
    }

    /// Bytes `from..upto` of the log.
    pub(crate) fn read_log(&self, from: u64, upto: u64) -> std::io::Result<Vec<u8>> {
        self.wal.read(from, upto)
    }

    /// Puts the log of this table in the place of that of `old`.
    pub(crate) fn replace_log(
        &self,
        old: &Self,
        place: &Path,
        rename: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        self.wal.replace(&old.wal, rename, place)
    }

    #[cfg(test)]
    pub(crate) fn is_synced(&self) -> bool {
        self.synced_bytes() == self.wal.written.load(Ordering::Acquire)
    }

    /// As if no sync of the log had worked yet.
    #[cfg(all(test, unix))]
    pub(crate) fn forget_syncs(&self) {
        self.wal.synced.lock().bytes = 0;
    }

    #[cfg(test)]
    pub(crate) fn synced_bytes(&self) -> u64 {
        self.wal.synced.lock().bytes
    }

    /// Append a batch of CRC32-framed Upserts with a single WAL flush and single memtable lock.
    /// Batches of `>= 64` documents tokenize and serialize in parallel while preserving input order.
    /// Calls `before_write` when nothing about the documents can be refused any more.
    ///
    /// `gone` are IDs of other documents to delete, in the same write.
    pub fn insert_batch(
        &self,
        docs: Vec<DocInput>,
        gone: &[u64],
        schema: &IndexSchema,
        before_write: impl FnOnce() -> std::io::Result<()>,
    ) -> std::io::Result<u64> {
        let added_docs = docs.len();
        check_slot_capacity(self.fresh.inner.read().docs.len(), added_docs)?;
        let avgdl = self.avgdl();
        // `after` is how many documents of the batch follow these.
        let prepare = |docs: Vec<DocInput>, after: usize| {
            let bytes = docs.iter().map(wal_frame_size).sum();
            let mut frames = Vec::with_capacity(bytes);
            let mut group = Group::new(schema, avgdl, bytes);
            let mut left = after + docs.len();
            for doc in docs {
                left -= 1;
                push_wal_doc(&mut frames, &doc, if left > 0 { WAL_MORE } else { 0 })?;
                group.add(doc)?;
            }
            Ok::<_, std::io::Error>((frames, group.finish()))
        };
        #[cfg(target_family = "wasm")]
        let (mut frames, mut groups) = {
            let (frames, group) = prepare(docs, 0)?;
            (frames, vec![group])
        };
        #[cfg(not(target_family = "wasm"))]
        let (mut frames, mut groups) = if docs.len() >= 64 {
            // The threads of a pool that ends, as `FillThreads` do, keep nothing.
            if rayon::current_thread_index().is_none() {
                crate::maintenance::POOL_HAS_WRITTEN.store(true, Ordering::Relaxed);
            }
            let (all, size) = (docs.len(), group_size(docs.len()));
            let after = |n: usize| all.saturating_sub((n + 1) * size);
            let groups = docs.into_par_iter().chunks(size).enumerate();
            let prepared: std::io::Result<Vec<(Vec<u8>, Prepared)>> =
                groups.map(|(n, docs)| prepare(docs, after(n))).collect();
            let (frames, groups): (Vec<_>, _) = prepared?.into_iter().unzip();
            (frames.concat(), groups)
        } else {
            let (frames, group) = prepare(docs, 0)?;
            (frames, vec![group])
        };
        if !gone.is_empty() {
            let (mut both, deleted) = deletes(gone, WAL_MORE)?;
            both.append(&mut frames);
            frames = both;
            groups.insert(0, deleted);
        }
        before_write()?;
        let mut wal = self.wal.wal.lock();
        check_slot_capacity(self.fresh.inner.read().docs.len(), added_docs)?;
        let new_offset = self.wal.append(&mut wal, &frames)?;
        self.apply_changes(groups, |_| {});
        Ok(new_offset)
    }

    /// Append a batch of CRC32-framed Deletes under one WAL flush and one memtable lock.
    pub fn delete_batch(&self, doc_ids: &[u64]) -> std::io::Result<u64> {
        let (frames, deleted) = deletes(doc_ids, 0)?;
        let mut wal = self.wal.wal.lock();
        let new_offset = self.wal.append(&mut wal, &frames)?;
        self.apply_changes(vec![deleted], |_| {});
        Ok(new_offset)
    }

    pub fn get_doc(&self, doc_id: u64) -> Option<DocInput> {
        if self.is_empty() {
            return None;
        }
        let parts = self.read();
        let found = parts.iter().find_map(|p| {
            let place = p.find(doc_id)?;
            Some(DocInput::clone(&p.docs[place as usize].doc))
        });
        found
    }

    /// What `read` makes of the document in a slot, which never changes once written.
    fn at<T>(&self, slot: u32, read: impl Fn(&DocInput) -> T) -> Option<T> {
        self.read().at(slot).map(|(part, place)| read(&part.docs[place].doc))
    }

    /// The document in a slot.
    pub fn doc_at(&self, slot: u32) -> Option<DocInput> {
        self.at(slot, DocInput::clone)
    }

    /// Whether a document has more than one value in an own field.
    pub(crate) fn has_several(&self, field: (&str, FieldKind)) -> bool {
        self.read().iter().any(|part| part.own.has_several(field))
    }

    /// The caller's string ID of the document in a slot.
    pub fn key_at(&self, slot: u32) -> Option<String> {
        self.at(slot, |doc| doc.key.clone())
    }

    /// The IDs of the documents that `filter` allows.
    pub fn live_ids(&self, filter: &FilterSpec) -> Vec<u64> {
        let mut ids = Vec::new();
        // A job that writes, and no search.
        let clock = Clock::new(Some(0), None);
        let ticks = Ticks::new(&clock);
        for part in self.read().iter() {
            let filter = TableFilter::new(part, filter, &ticks);
            if let Some(places) = filter.included_places(part).filter(|p| p.len() < part.docs.len())
            {
                ids.extend(
                    places
                        .iter()
                        .copied()
                        .filter(|&place| part.allows(place, &filter))
                        .map(|place| part.docs[place as usize].doc.id),
                );
            } else {
                let allowed =
                    (0..).zip(&part.docs).filter(|&(place, _)| part.allows(place, &filter));
                ids.extend(allowed.map(|(_, d)| d.doc.id));
            }
        }
        ids
    }

    /// Those of `slots`, which a search found, whose documents pass `filter`.
    pub(crate) fn passing(&self, slots: &[u32], filter: &FilterSpec, clock: &Clock) -> Vec<u32> {
        let (ticks, steps) = (Ticks::new(clock), filter.steps());
        let parts = self.read();
        let filters: Vec<_> =
            parts.iter().map(|part| (part, TableFilter::new(part, filter, &ticks))).collect();
        let passes = |&slot: &u32| {
            if steps <= 1 {
                ticks.tick(1);
            }
            let at = filters.iter().rev().find(|(part, _)| part.base <= slot);
            at.is_some_and(|(part, tf)| tf.allows(part, slot - part.base))
        };
        slots.iter().copied().filter(passes).collect()
    }

    /// Those of `slots` whose documents have the same values in the order.
    pub(crate) fn equal_in_order(
        &self,
        slots: &[u32],
        order: SortOrder<'_>,
        values: &[SortValue],
        clock: &Clock,
    ) -> Vec<u32> {
        let ticks = Ticks::new(clock);
        let tables = self.read();
        let equal = tables.places_of(slots).flat_map(|(part, places)| {
            let equal = TableOrder::new(&part.own, order, values, &ticks).equal(&places);
            equal.into_iter().map(|place| part.base + place)
        });
        equal.collect()
    }

    /// Counts an own field in the documents in `slots`, once for each table.
    pub(crate) fn tally(
        &self,
        slots: &[u32],
        wanted: &OwnCount,
        clock: &Clock,
    ) -> Vec<Tally<'static>> {
        let ticks = Ticks::new(clock);
        let tables = self.read();
        let of_table = |(part, places): (&L0Part<'_>, Vec<u32>)| {
            Tally::of_table(&part.own, &places, wanted, &ticks)
        };
        tables.places_of(slots).map(of_table).collect()
    }

    pub(crate) fn live_docs(&self) -> Vec<Arc<DocInput>> {
        self.live_docs_from(0)
    }

    pub(crate) fn live_docs_from(&self, slots: usize) -> Vec<Arc<DocInput>> {
        let mut docs = Vec::new();
        for part in self.read().iter() {
            let skip = slots.saturating_sub(part.base as usize);
            let live = (0..).zip(&part.docs).skip(skip).filter(|&(place, _)| part.is_live(place));
            docs.extend(live.map(|(_, d)| Arc::clone(&d.doc)));
        }
        docs
    }

    /// The slots of the documents that have any of `stems`.
    pub(crate) fn slots_with_any(&self, stems: &[String]) -> FxHashSet<u32> {
        let mut slots = FxHashSet::default();
        for part in self.read().iter() {
            let lists = stems.iter().filter_map(|st| part.postings.get(st));
            slots.extend(lists.flatten().map(|p| part.base + p.local_idx()));
        }
        slots
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "L0 term scorer with global IDFs, field weights, proximity boost, exclusions and optional facets"
    )]
    pub(crate) fn search_terms(
        &self,
        clock: &Clock,
        stems: &[String],
        term_idfs: Option<&[f32]>,
        require_all: bool,
        field_mask: FieldMask,
        filter: &FilterSpec,
        exclude: L0Exclude<'_>,
        field_weights: Option<FieldWeights>,
        enable_proximity_boost: bool,
        total_corpus_docs: u32,
        sort_by: SortBy,
        limit: usize,
        max_matches: u64,
        facets_out: Option<&mut L0Counts>,
        typed: Option<&TypedWords>,
    ) -> (Vec<L0Hit>, u64) {
        if max_matches == u64::MAX {
            self.search_terms_inner::<false>(
                clock,
                stems,
                term_idfs,
                require_all,
                field_mask,
                filter,
                exclude,
                field_weights,
                enable_proximity_boost,
                total_corpus_docs,
                sort_by,
                limit,
                u64::MAX,
                facets_out,
                typed,
            )
        } else {
            self.search_terms_capped(
                clock,
                stems,
                term_idfs,
                require_all,
                field_mask,
                filter,
                exclude,
                field_weights,
                enable_proximity_boost,
                total_corpus_docs,
                sort_by,
                limit,
                max_matches,
                facets_out,
                typed,
            )
        }
    }

    #[cold]
    #[inline(never)]
    #[expect(clippy::too_many_arguments, reason = "grouped capped L0 term scorer")]
    fn search_terms_capped(
        &self,
        clock: &Clock,
        stems: &[String],
        term_idfs: Option<&[f32]>,
        require_all: bool,
        field_mask: FieldMask,
        filter: &FilterSpec,
        exclude: L0Exclude<'_>,
        field_weights: Option<FieldWeights>,
        enable_proximity_boost: bool,
        total_corpus_docs: u32,
        sort_by: SortBy,
        limit: usize,
        max_matches: u64,
        facets_out: Option<&mut L0Counts>,
        typed: Option<&TypedWords>,
    ) -> (Vec<L0Hit>, u64) {
        self.search_terms_inner::<true>(
            clock,
            stems,
            term_idfs,
            require_all,
            field_mask,
            filter,
            exclude,
            field_weights,
            enable_proximity_boost,
            total_corpus_docs,
            sort_by,
            limit,
            max_matches,
            facets_out,
            typed,
        )
    }

    #[expect(clippy::too_many_arguments, reason = "specialized L0 term scorer")]
    fn search_terms_inner<const CAPPED: bool>(
        &self,
        clock: &Clock,
        stems: &[String],
        term_idfs: Option<&[f32]>,
        require_all: bool,
        field_mask: FieldMask,
        filter: &FilterSpec,
        exclude: L0Exclude<'_>,
        field_weights: Option<FieldWeights>,
        enable_proximity_boost: bool,
        total_corpus_docs: u32,
        sort_by: SortBy,
        limit: usize,
        max_matches: u64,
        facets_out: Option<&mut L0Counts>,
        typed: Option<&TypedWords>,
    ) -> (Vec<L0Hit>, u64) {
        if self.is_empty() || stems.is_empty() {
            return (Vec::new(), 0);
        }
        let parts = self.read();
        let ticks = Ticks::new(clock);
        let do_prox = enable_proximity_boost && (2..=16).contains(&stems.len());
        let (mut page, mut total) = (Page::new(sort_by, limit, &ticks), 0u64);
        let mut facets = facets_out.as_deref().map(FacetCounter::new);
        for part in parts.iter() {
            if CAPPED && total > max_matches {
                break;
            }
            let list = |(i, stem): (usize, &String)| {
                let list = part.postings.get(stem)?;
                let known = term_idfs.and_then(|idfs| idfs.get(i).copied());
                let new = || idf(total_corpus_docs.max(1), parts.live_df(stem));
                ticks.tick_list(list.len() as u32);
                Some((list.as_slice(), known.unwrap_or_else(new)))
            };
            let lists: Vec<Rest<'_>> = stems.iter().enumerate().filter_map(list).collect();
            if lists.is_empty() || (require_all && lists.len() < stems.len()) {
                continue;
            }
            let wanted = Wanted::new(part, &ticks, filter, exclude, field_mask, field_weights);
            let listed: Vec<_> = lists.iter().map(|(l, _)| wanted.filter.listed(part, l)).collect();
            let lists: Vec<Rest<'_>> =
                listed.iter().zip(&lists).map(|(list, (_, idf))| (&**list, *idf)).collect();
            // Where each word is in what `found` gives, and the most that all words as typed add.
            let typed = typed.map(|typed| {
                let has_list = |stem: &&String| part.postings.contains_key(*stem);
                let at: Vec<_> = stems.iter().filter(has_list).map(|s| typed.place(s)).collect();
                let of = |(at, (_, idf)): (&Option<usize>, &Rest<'_>)| at.map(|_| idf * TYPED_GAIN);
                let most = at.iter().zip(&lists).filter_map(of).sum::<f32>();
                (typed, at, most)
            });
            // The most that words close together add: this times 3, in the title.
            let near = 0.85 * lists.iter().map(|(_, idf)| idf).sum::<f32>();
            let can_prox = do_prox && lists.len() == stems.len();
            let mut positions: Vec<&[u32]> = Vec::new();
            let mut hit = |place: u32, mut score: f32, matched: usize| -> bool {
                if require_all && matched < stems.len() {
                    return true;
                }
                total += 1;
                if CAPPED && total > max_matches {
                    return false;
                }
                let doc = &part.docs[place as usize].doc;
                if let Some(facets) = &mut facets {
                    facets.add(doc, part.base + place);
                }
                let has_all = can_prox && matched == stems.len();
                let most_near = if has_all { near * 3.0 } else { 0.0 };
                if let Some((typed, at, most)) = &typed {
                    // Reading the text of a document takes long, so only of those that can get on the page.
                    if page.takes((score + most_near + most) * SLACK) {
                        score = wanted.score_typed(place, &lists, typed, at);
                    }
                }
                if has_all && page.takes(score + near * 3.0) {
                    positions.clear();
                    for (list, _) in &lists {
                        if let Ok(i) = list.binary_search_by_key(&place, |p| p.local_idx()) {
                            positions.push(part.places_of(&list[i], &ticks));
                        }
                    }
                    let allowed = if part.lengths[3] > 0 { 0b1111 } else { 0b0111 };
                    if let Some(factor) =
                        best_weighted_proximity_masked(&positions, allowed, &ticks)
                    {
                        score += near * factor;
                    }
                }
                page.offer(part, place, score, None);
                true
            };
            if let [(list, idf)] = lists[..] {
                for &p in list {
                    if let Some(score) = wanted.score(p, idf) {
                        if !hit(p.local_idx(), score, 1) && CAPPED {
                            return (Vec::new(), total);
                        }
                    }
                }
                continue;
            }
            if lists.iter().map(|(list, _)| list.len()).sum::<usize>() <= FEW_POSTINGS {
                let mut found: Vec<(u32, f32)> = Vec::with_capacity(FEW_POSTINGS);
                for &(list, idf) in &lists {
                    let scored = |&p: &L0Posting| Some((p.local_idx(), wanted.score(p, idf)?));
                    found.extend(list.iter().filter_map(scored));
                }
                // Keeps the order of the words, because the last bits of a sum depend on it.
                crate::sort::stable_by(&mut found, |a, b| a.0.cmp(&b.0));
                for of_doc in found.chunk_by(|a, b| a.0 == b.0) {
                    if !hit(of_doc[0].0, of_doc.iter().map(|f| f.1).sum(), of_doc.len()) && CAPPED {
                        return (Vec::new(), total);
                    }
                }
                continue;
            }
            let mut rest = lists.clone();
            let mut window = ScoreWindow::default();
            while let Some(base) = next_window(rest.iter()) {
                ticks.tick(WINDOW_STEPS);
                for list in &mut rest {
                    let idf = list.1;
                    for &p in take_window(list, base) {
                        if let Some(score) = wanted.score(p, idf) {
                            window.add((p.local_idx() - base) as usize, score, 0);
                        }
                    }
                }
                if CAPPED {
                    let mut exceeded = false;
                    window.drain(|slot, score, matched, _| {
                        if !exceeded && !hit(base + slot, score, matched as usize) {
                            exceeded = true;
                        }
                    });
                    if exceeded {
                        return (Vec::new(), total);
                    }
                } else {
                    window.drain(|slot, score, matched, _| {
                        let _ = hit(base + slot, score, matched as usize);
                    });
                }
            }
        }
        if CAPPED && total > max_matches {
            return (Vec::new(), total);
        }
        if let (Some(out), Some(facets)) = (facets_out, facets) {
            facets.finish(out, &ticks);
        }
        (page.finish(), total)
    }

    /// Strict AND across synonym groups on L0: every group must match at least one stem. A group
    /// names its stems by their positions in `flat_stems`.
    #[expect(
        clippy::too_many_arguments,
        reason = "L0 synonym-group AND scorer matching L1 semantics"
    )]
    pub(crate) fn search_synonym_and(
        &self,
        clock: &Clock,
        groups: &[Vec<usize>],
        flat_stems: &[String],
        term_idfs: Option<&[f32]>,
        field_mask: FieldMask,
        filter: &FilterSpec,
        exclude: L0Exclude<'_>,
        field_weights: Option<FieldWeights>,
        total_corpus_docs: u32,
        sort_by: SortBy,
        limit: usize,
        max_matches: u64,
        facets_out: Option<&mut L0Counts>,
        typed: Option<&TypedWords>,
    ) -> (Vec<L0Hit>, u64) {
        if self.is_empty() || groups.is_empty() {
            return (Vec::new(), 0);
        }
        let ticks = Ticks::new(clock);
        let parts = self.read();
        let (mut page, mut total) = (Page::new(sort_by, limit, &ticks), 0u64);
        let mut facets = facets_out.as_deref().map(FacetCounter::new);
        for part in parts.iter() {
            let list = |&i: &usize| {
                let list = part.postings.get(&flat_stems[i])?;
                let known = term_idfs.and_then(|idfs| idfs.get(i).copied());
                let new = || idf(total_corpus_docs.max(1), parts.live_df(&flat_stems[i]));
                ticks.tick_list(list.len() as u32);
                Some((list.as_slice(), known.unwrap_or_else(new)))
            };
            let mut lists: Vec<Vec<Rest<'_>>> =
                groups.iter().map(|g| g.iter().filter_map(list).collect()).collect();
            if lists.iter().any(Vec::is_empty) {
                continue;
            }
            let wanted = Wanted::new(part, &ticks, filter, exclude, field_mask, field_weights);
            let all: Vec<Rest<'_>> = lists.iter().flatten().copied().collect();
            let listed: Vec<_> = all.iter().map(|(l, _)| wanted.filter.listed(part, l)).collect();
            for (list, listed) in lists.iter_mut().flatten().zip(&listed) {
                list.0 = listed;
            }
            // For each group its lists, with where each word is in what `found` gives, and the most that all
            // words as typed add.
            let typed = typed.map(|typed| {
                let of = |&i: &usize| Some((list(&i)?, typed.place(&flat_stems[i])));
                let lists: Vec<Vec<_>> =
                    groups.iter().map(|g| g.iter().filter_map(of).collect()).collect();
                let most = |group: &Vec<(Rest<'_>, _)>| {
                    group.iter().map(|((_, idf), _)| idf * TYPED_GAIN).fold(0.0, f32::max)
                };
                let most = lists.iter().map(most).sum::<f32>();
                (typed, lists, most)
            });
            let mut window = ScoreWindow::default();
            // For each document of a window, how many groups it has so far, and the sum of their scores.
            // In whole numbers, as in segments, so that equal docs tie exactly in any order.
            let mut sums = vec![(0usize, 0u128); WINDOW];
            while let Some(base) = next_window(lists.iter().flatten()) {
                for (before, group) in lists.iter_mut().enumerate() {
                    for list in group {
                        ticks.tick(1);
                        let idf = list.1;
                        for &p in take_window(list, base) {
                            let slot = (p.local_idx() - base) as usize;
                            if sums[slot].0 == before {
                                if let Some(score) = wanted.score(p, idf) {
                                    window.raise(slot, score);
                                }
                            }
                        }
                    }
                    window.drain(|slot, score, _, _| {
                        let sum = &mut sums[slot as usize];
                        *sum = (before + 1, sum.1 + whole_score(score));
                    });
                }
                for (place, sum) in (base..).zip(&mut sums) {
                    let (matched, score) = std::mem::take(sum);
                    if matched == groups.len() {
                        total += 1;
                        if total > max_matches {
                            return (Vec::new(), total);
                        }
                        let doc = &part.docs[place as usize].doc;
                        if let Some(facets) = &mut facets {
                            facets.add(doc, part.base + place);
                        }
                        let mut score = from_whole_score(score);
                        if let Some((typed, groups, most)) = &typed {
                            if page.takes((score + most) * SLACK) {
                                ticks.tick(READ_STEPS);
                                let found =
                                    typed.found([&doc.title, &doc.code, &doc.body, &doc.heading]);
                                let of = |&((list, idf), at): &(Rest<'_>, Option<usize>)| {
                                    let here = list.binary_search_by_key(&place, |p| p.local_idx());
                                    let is_typed = at.is_some_and(|at| found >> at & 1 != 0);
                                    let typed = if is_typed { TYPED } else { 0 };
                                    wanted.score_as(list[here.ok()?], idf, typed)
                                };
                                let best = |group: &Vec<_>| {
                                    whole_score(group.iter().filter_map(of).fold(0.0, f32::max))
                                };
                                score = from_whole_score(groups.iter().map(best).sum());
                            }
                        }
                        page.offer(part, place, score, None);
                    }
                }
            }
        }
        if let (Some(out), Some(facets)) = (facets_out, facets) {
            facets.finish(out, &ticks);
        }
        (page.finish(), total)
    }

    #[expect(clippy::too_many_arguments, reason = "L0 phrase scorer with slop and exclusions")]
    pub(crate) fn search_phrase(
        &self,
        clock: &Clock,
        stems: &[String],
        slop: u32,
        cjk_cont: &[bool],
        field_mask: FieldMask,
        field_weights: Option<FieldWeights>,
        term_idfs: Option<&[f32]>,
        filter: &FilterSpec,
        exclude: L0Exclude<'_>,
        total_corpus_docs: u32,
        sort_by: SortBy,
        limit: usize,
        max_matches: u64,
        facets_out: Option<&mut L0Counts>,
    ) -> (Vec<L0Hit>, u64) {
        if self.is_empty() || stems.is_empty() {
            return (Vec::new(), 0);
        }
        let field_weights = field_weights.map(FieldWeights::sanitized);
        let ticks = Ticks::new(clock);
        let parts = self.read();
        let (mut page, mut total) = (Page::new(sort_by, limit, &ticks), 0u64);
        let mut facets = facets_out.as_deref().map(FacetCounter::new);
        // The places of a word that comes again are counted once.
        let places = Places::of(stems);
        let same: Vec<usize> = stems.iter().filter_map(|stem| places.find(stem)).collect();
        let mut scores = vec![0.0; stems.len()];
        'parts: for guard in parts.iter() {
            let score_of = |idf: f32, p: &L0Posting| match field_weights {
                Some(fw) => {
                    let (title, code, body, heading) = count_field_tfs(guard.places_of(p, &ticks));
                    bm25f_weighted_score(idf, title, code, body, heading, fw)
                }
                None => bm25f_score_from_qtf(idf, p.packed_tf()),
            };
            let mut lists: Vec<&[L0Posting]> = Vec::with_capacity(stems.len());
            let mut idfs: Vec<f32> = Vec::with_capacity(stems.len());
            let n_docs = total_corpus_docs.max(1);
            for (si, st) in stems.iter().enumerate() {
                let Some(pl) = guard.postings.get(st) else {
                    continue 'parts;
                };
                ticks.tick_list(pl.len() as u32);
                lists.push(pl.as_slice());
                let tidf = term_idfs
                    .and_then(|s| s.get(si).copied())
                    .unwrap_or_else(|| idf(n_docs, parts.live_df(st)));
                idfs.push(tidf);
            }
            let wanted = Wanted::new(guard, &ticks, filter, exclude, field_mask, field_weights);
            let listed: Vec<_> = lists.iter().map(|l| wanted.filter.listed(guard, l)).collect();
            let lists: Vec<&[L0Posting]> = listed.iter().map(|list| &**list).collect();
            let mut cursors = vec![0usize; lists.len()];
            let mut term_pos: Vec<&[u32]> = Vec::with_capacity(stems.len());
            let steps = 1 + lists.len() as u32 / 8;
            for p0 in lists[0] {
                ticks.tick(steps);
                let target = p0.local_idx();
                if !wanted.allows(target) {
                    continue;
                }
                let mut matched = true;
                let mut score = score_of(idfs[0], p0);
                scores[0] = score;
                term_pos.clear();
                term_pos.push(guard.places_of(p0, &ticks));

                for i in 1..lists.len() {
                    let pl = lists[i];
                    let c = &mut cursors[i];
                    while *c < pl.len() && pl[*c].local_idx() < target {
                        *c += 1;
                    }
                    if *c < pl.len() && pl[*c].local_idx() == target {
                        if same[i] == i {
                            scores[i] = score_of(idfs[i], &pl[*c]);
                        }
                        score += scores[same[i]];
                        term_pos.push(guard.places_of(&pl[*c], &ticks));
                    } else {
                        matched = false;
                        break;
                    }
                }
                if matched {
                    let found = if field_mask == FieldMask::All && field_weights.is_none() {
                        find_phrase(&term_pos, slop, cjk_cont, &ticks)
                    } else {
                        let has = |p| field_mask.has(p) && field_weights.is_none_or(|fw| fw.has(p));
                        // A word that the phrase repeats has one list, which is copied once.
                        let mut wanted: FxHashMap<*const u32, Vec<u32>> = FxHashMap::default();
                        for at in &term_pos {
                            let keep = || at.iter().copied().filter(|&p| has(p)).collect();
                            wanted.entry(at.as_ptr()).or_insert_with(keep);
                        }
                        let slices: Vec<&[u32]> =
                            term_pos.iter().map(|at| wanted[&at.as_ptr()].as_slice()).collect();
                        find_phrase(&slices, slop, cjk_cont, &ticks)
                    };
                    if let Some((in_title, first_body_pos)) = found {
                        total += 1;
                        if total > max_matches {
                            return (Vec::new(), total);
                        }
                        let doc = &guard.docs[target as usize].doc;
                        if let Some(facets) = &mut facets {
                            facets.add(doc, guard.base + target);
                        }
                        let boost = if in_title { 2.5 } else { 1.0 };
                        page.offer(guard, target, score * boost, first_body_pos);
                    }
                }
            }
        }
        if let (Some(out), Some(facets)) = (facets_out, facets) {
            facets.finish(out, &ticks);
        }
        (page.finish(), total)
    }

    #[expect(clippy::too_many_arguments, reason = "L0 match-all scorer with cap and facets")]
    pub(crate) fn search_match_all(
        &self,
        clock: &Clock,
        filter: &FilterSpec,
        exclude: L0Exclude<'_>,
        sort_by: SortBy,
        limit: usize,
        max_matches: u64,
        facets_out: Option<&mut L0Counts>,
    ) -> (Vec<L0Hit>, u64) {
        if self.is_empty() {
            return (Vec::new(), 0);
        }
        let ticks = Ticks::new(clock);
        let parts = self.read();
        let sort_by = if sort_by == SortBy::Relevance { SortBy::IdAsc } else { sort_by };
        let (mut page, mut total) = (Page::new(sort_by, limit, &ticks), 0u64);
        let mut facets = facets_out.as_deref().map(FacetCounter::new);
        for part in parts.iter() {
            let wanted = Wanted::new(part, &ticks, filter, exclude, FieldMask::All, None);
            if let Some(places) =
                wanted.filter.included_places(part).filter(|p| p.len() < part.docs.len())
            {
                for (i, &place) in places.iter().enumerate() {
                    ticks.turn(i);
                    if wanted.allows(place) {
                        total += 1;
                        if total > max_matches {
                            return (Vec::new(), total);
                        }
                        if let Some(facets) = &mut facets {
                            facets.add(&part.docs[place as usize].doc, part.base + place);
                        }
                        page.offer(part, place, 1.0, None);
                    }
                }
                continue;
            }
            for (place, entry) in (0..).zip(&part.docs) {
                ticks.turn(place as usize);
                if wanted.allows(place) {
                    total += 1;
                    if total > max_matches {
                        return (Vec::new(), total);
                    }
                    if let Some(facets) = &mut facets {
                        facets.add(&entry.doc, part.base + place);
                    }
                    page.offer(part, place, 1.0, None);
                }
            }
        }
        if let (Some(out), Some(facets)) = (facets_out, facets) {
            facets.finish(out, &ticks);
        }
        (page.finish(), total)
    }

    /// The four of these call `found` with the stem of each word, which can be the stem of others too.
    pub(crate) fn stems_with_prefix(
        &self,
        prefix: &str,
        field_mask: FieldMask,
        ticks: &Ticks<'_>,
        mut found: impl FnMut(&str),
    ) {
        if self.is_empty() || prefix.is_empty() || prefix.contains('\0') {
            return;
        }
        let start = format!("\0{prefix}");
        for part in self.read().iter() {
            let words = ticks.each(part.surfaces.with(&start, part.seen_words));
            part.surfaces.stems_of(words, field_mask, part.last_gone, &mut found);
        }
    }

    /// Whether any live document in memory allowed by `filter` has one of `exact_stems` or a word
    /// starting with `prefix` in `field_mask`. Reuses at most one prepared `TableFilter` per L0
    /// part across all exact, synonym, and prefix probes.
    pub(crate) fn has_live_terms_or_prefix(
        &self,
        exact_stems: &[String],
        prefix: &str,
        field_mask: FieldMask,
        filter: &FilterSpec,
        ticks: &Ticks<'_>,
    ) -> bool {
        if self.is_empty() {
            return false;
        }
        let tables = self.read();
        let filtered = !filter.is_empty();
        let mut filters: [Option<TableFilter<'_>>; 2] = [None, None];
        let mut checked_stems: KeyedSet<&str> = KeyedSet::default();
        for stem in exact_stems {
            if checked_stems.insert(stem.as_str())
                && tables.has_live_in_field_with(
                    stem,
                    field_mask,
                    filter,
                    filtered,
                    &mut filters,
                    ticks,
                )
            {
                return true;
            }
        }
        if prefix.is_empty() || prefix.contains('\0') {
            return false;
        }
        let start = format!("\0{prefix}");
        for part in tables.iter() {
            for n in ticks.each(part.surfaces.with(&start, part.seen_words)) {
                let in_field = match field_mask {
                    FieldMask::Heading => part.surfaces.words[n].headed <= part.last_gone,
                    _ if field_mask.is_title_or_code() => {
                        part.surfaces.words[n].titled <= part.last_gone
                    }
                    _ => true,
                };
                if in_field {
                    let stem = part.surfaces.stem(n);
                    if checked_stems.insert(stem)
                        && tables.has_live_in_field_with(
                            stem,
                            field_mask,
                            filter,
                            filtered,
                            &mut filters,
                            ticks,
                        )
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub(crate) fn stems_with_end(
        &self,
        end: &str,
        field_mask: FieldMask,
        ticks: &Ticks<'_>,
        mut found: impl FnMut(&str),
    ) {
        if self.is_empty() || end.is_empty() {
            return;
        }
        for part in self.read().iter() {
            let words = &part.surfaces;
            let fits = |n: &usize| {
                ticks.turn(*n);
                words.word(*n).ends_with(end)
            };
            let fits = (0..part.seen_words).filter(fits);
            words.stems_of(fits, field_mask, part.last_gone, &mut found);
        }
    }

    /// Of the words that contain `needle`, which has two bytes or more.
    pub(crate) fn stems_with_infix(
        &self,
        needle: &str,
        field_mask: FieldMask,
        ticks: &Ticks<'_>,
        mut found: impl FnMut(&str),
    ) {
        if self.is_empty() || needle.len() < 2 || needle.contains('\0') {
            return;
        }
        for part in self.read().iter() {
            let words = ticks.each(part.surfaces.with(needle, part.seen_words));
            part.surfaces.stems_of(words, field_mask, part.last_gone, &mut found);
        }
    }

    pub(crate) fn stems_near(
        &self,
        lower: &str,
        max_dist: u8,
        field_mask: FieldMask,
        ticks: &Ticks<'_>,
        mut found: impl FnMut(&str),
    ) {
        if self.is_empty() {
            return;
        }
        for part in self.read().iter() {
            let words = &part.surfaces;
            let is_near = |n: &usize| {
                ticks.tick(1);
                damerau_levenshtein_bounded(lower, words.word(*n), max_dist).is_some()
            };
            let near = (0..part.seen_words).filter(is_near);
            words.stems_of(near, field_mask, part.last_gone, &mut found);
        }
    }

    /// Calls `found(surface, stem, dist)` for each in-memory surface spelling within `max_dist`
    /// UTF-8 byte edits of `lower` in `field_mask`.
    pub(crate) fn surfaces_near(
        &self,
        lower: &str,
        max_dist: u8,
        field_mask: FieldMask,
        ticks: &Ticks<'_>,
        mut found: impl FnMut(&str, &str, u8),
    ) {
        if self.is_empty() {
            return;
        }
        for part in self.read().iter() {
            let words = &part.surfaces;
            for n in 0..part.seen_words {
                ticks.tick(1);
                let w = words.word(n);
                if let Some(d) = damerau_levenshtein_bounded(lower, w, max_dist) {
                    let is_in = match field_mask {
                        FieldMask::Heading => words.words[n].headed <= part.last_gone,
                        _ if field_mask.is_title_or_code() => {
                            words.words[n].titled <= part.last_gone
                        }
                        _ => true,
                    };
                    if is_in {
                        found(w, words.stem(n), d);
                    }
                }
            }
        }
    }

    /// Calls `found(stem)` for each in-memory non-CJK surface spelling of exact byte length `len`
    /// in `field_mask`.
    pub(crate) fn non_cjk_stems_of_len(
        &self,
        len: usize,
        field_mask: FieldMask,
        ticks: &Ticks<'_>,
        mut found: impl FnMut(&str),
    ) {
        if self.is_empty() {
            return;
        }
        for part in self.read().iter() {
            let words = &part.surfaces;
            for n in 0..part.seen_words {
                ticks.tick(1);
                let w = words.word(n);
                if w.len() == len && !w.chars().next().is_some_and(crate::analyzer::is_cjk_start) {
                    let is_in = match field_mask {
                        FieldMask::Heading => words.words[n].headed <= part.last_gone,
                        _ if field_mask.is_title_or_code() => {
                            words.words[n].titled <= part.last_gone
                        }
                        _ => true,
                    };
                    if is_in {
                        found(words.stem(n));
                    }
                }
            }
        }
    }

    /// Whether a document had just this word, also one that was replaced or deleted.
    pub(crate) fn has_word(&self, word: &str) -> bool {
        self.accents_of(word).is_some()
    }

    /// Whether a document writes the word with accents, or `None` when none has it.
    pub(crate) fn accents_of(&self, word: &str) -> Option<bool> {
        let of_part = |p: &L0Part<'_>| {
            let words = &p.surfaces;
            let n = number_of(&words.numbers, &words.hash, word, |n| words.word(n)).ok()?;
            (n < p.seen_words).then(|| words.with_accents.contains(&n))
        };
        self.read().iter().filter_map(of_part).reduce(|a, b| a | b)
    }

    /// The words that `wanted` picks, also those of documents that were replaced or deleted.
    pub(crate) fn words(&self, clock: &Clock, wanted: impl Fn(&str) -> bool) -> Vec<String> {
        let (parts, ticks) = (self.read(), Ticks::new(clock));
        let words = parts.iter().flat_map(|p| (0..p.seen_words).map(|n| p.surfaces.word(n)));
        let words = words.inspect(|_| ticks.tick(1));
        words.filter(|w| wanted(w)).map(str::to_owned).collect()
    }
}

/// A matching document in memory.
#[derive(Debug, Clone, Copy)]
pub struct L0Hit {
    pub id: u64,
    /// Where the version that matched is. `L0Memtable::doc_at` returns that version even after it
    /// was replaced or deleted.
    pub slot: u32,
    pub score: f32,
    pub body_pos: Option<u32>,
    pub year: u32,
}

impl L0Hit {
    const fn new(slot: u32, doc: &DocInput, score: f32, body_pos: Option<u32>) -> Self {
        Self { id: doc.id, slot, score, body_pos, year: doc.year }
    }
}

/// Order of documents with equal scores, which is also their order on disk: the customer, then the first
/// own fields or, without a list of fields, the status and the latest year, then the ID.
pub(crate) type CanonicalKey = (u32, SortKey, u64);

pub(crate) fn canonical_key(fields: &FieldList, doc: &DocInput) -> CanonicalKey {
    let order = fields.disk_places();
    let place = if order == DiskOrder::default() {
        key_without_fields(doc)
    } else {
        sort_key_of(&fields.own, order, &doc.extra)
    };
    (doc.tenant_id, place, doc.id)
}

#[inline]
pub(crate) fn key_without_fields(doc: &DocInput) -> SortKey {
    [pack_status_key(&doc.status), u64::from(u32::MAX - doc.year)]
}

/// The best `limit` hits so far, in the order asked for.
pub(crate) struct Page<'t, 'a> {
    sort_by: SortBy,
    limit: usize,
    hits: Vec<(L0Hit, CanonicalKey)>,
    /// The last hit of a full page. Whatever comes after it needs no look.
    last: Option<(L0Hit, CanonicalKey)>,
    ticks: &'t Ticks<'a>,
}

impl<'t, 'a> Page<'t, 'a> {
    pub(crate) const fn new(sort_by: SortBy, limit: usize, ticks: &'t Ticks<'a>) -> Self {
        Self { sort_by, limit, hits: Vec::new(), last: None, ticks }
    }

    fn order(&self, a: &(L0Hit, CanonicalKey), b: &(L0Hit, CanonicalKey)) -> Order {
        let ((a, a_key), (b, b_key)) = (a, b);
        match self.sort_by {
            SortBy::Relevance => b.score.total_cmp(&a.score).then_with(|| a_key.cmp(b_key)),
            SortBy::YearDesc => b.year.cmp(&a.year).then_with(|| a.id.cmp(&b.id)),
            SortBy::YearAsc => a.year.cmp(&b.year).then_with(|| a.id.cmp(&b.id)),
            SortBy::IdAsc => a.id.cmp(&b.id),
            SortBy::IdDesc => b.id.cmp(&a.id),
        }
    }

    /// Whether a hit with this score can still get on the page.
    #[inline]
    fn takes(&self, score: f32) -> bool {
        self.sort_by != SortBy::Relevance || self.last.is_none_or(|(last, _)| score >= last.score)
    }

    /// Whether a document comes after `last`. Most do, so no hit is made for them: writing one to memory
    /// and reading it back at once takes longer than all the rest of a search of all documents.
    #[inline]
    fn is_after(
        &self,
        last: &(L0Hit, CanonicalKey),
        part: &L0Inner,
        place: u32,
        doc: &DocInput,
        score: f32,
    ) -> bool {
        let (hit, last_key) = last;
        match self.sort_by {
            // `takes` left out the lower scores. Many documents of a search tie.
            SortBy::Relevance if score > hit.score => false,
            SortBy::Relevance => {
                // One part after another, as the first ones mostly differ.
                let (customer, key, id) = last_key;
                let by_customer = doc.tenant_id.cmp(customer);
                let order = by_customer
                    .then_with(|| part.place_key(place, doc).cmp(key))
                    .then_with(|| doc.id.cmp(id));
                order == Order::Greater
            }
            SortBy::YearDesc => (hit.year, doc.id) > (doc.year, hit.id),
            SortBy::YearAsc => (doc.year, doc.id) > (hit.year, hit.id),
            SortBy::IdAsc => doc.id > hit.id,
            SortBy::IdDesc => doc.id < hit.id,
        }
    }

    #[inline]
    pub(crate) fn offer(
        &mut self,
        part: &L0Part<'_>,
        place: u32,
        score: f32,
        body_pos: Option<u32>,
    ) {
        if !self.takes(score) {
            return;
        }
        let doc = &part.docs[place as usize].doc;
        if self.last.as_ref().is_some_and(|last| self.is_after(last, part, place, doc, score)) {
            return;
        }
        let key = if self.sort_by == SortBy::Relevance {
            part.canonical_key(place)
        } else {
            CanonicalKey::default()
        };
        let hit = (L0Hit::new(part.base + place, doc, score, body_pos), key);
        if self.hits.is_empty() {
            self.hits.reserve(16);
        }
        self.hits.push(hit);
        #[cfg(test)]
        L0_PAGE_HIGH_WATER.set(L0_PAGE_HIGH_WATER.get().max(self.hits.len()));
        if self.hits.len() >= self.limit.saturating_mul(2).max(64) {
            self.cut();
            self.last = if self.hits.len() > crate::clock::LONG {
                self.ticks.each(self.hits.iter().copied()).max_by(|a, b| self.order(a, b))
            } else {
                self.hits.iter().copied().max_by(|a, b| self.order(a, b))
            };
        }
    }

    /// Leaves the best `limit` hits, in any order.
    #[inline(never)]
    fn cut(&mut self) {
        if self.hits.len() > self.limit {
            let mut hits = std::mem::take(&mut self.hits);
            self.ticks.select(&mut hits, self.limit, |a, b| self.order(a, b));
            hits.truncate(self.limit);
            self.hits = hits;
        }
    }

    pub(crate) fn finish(mut self) -> Vec<L0Hit> {
        self.cut();
        let mut hits = std::mem::take(&mut self.hits);
        self.ticks.stable_sort(&mut hits, |a, b| self.order(a, b));
        if hits.len() > crate::clock::LONG {
            finish_page_long(hits, self.ticks)
        } else {
            hits.into_iter().map(|(hit, _)| hit).collect()
        }
    }
}

#[cold]
#[inline(never)]
fn finish_page_long(hits: Vec<(L0Hit, CanonicalKey)>, ticks: &Ticks<'_>) -> Vec<L0Hit> {
    let mut out = Vec::with_capacity(hits.len());
    for (i, (hit, _)) in hits.into_iter().enumerate() {
        ticks.turn(i);
        out.push(hit);
    }
    out
}

/// What a search of the documents in memory gathers of all that it finds, as far as it is `Some`.
#[derive(Debug, Default)]
pub struct L0Counts {
    pub built_in: Option<FacetCounts>,
    pub slots: Option<Vec<u32>>,
}

#[cfg(test)]
thread_local! {
    static L0_SLOTS_HIGH_WATER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static L0_PAGE_HIGH_WATER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_l0_high_water() {
    L0_SLOTS_HIGH_WATER.set(0);
    L0_PAGE_HIGH_WATER.set(0);
}

#[cfg(test)]
pub(crate) fn l0_high_water() -> (usize, usize) {
    (L0_SLOTS_HIGH_WATER.get(), L0_PAGE_HIGH_WATER.get())
}

/// Counts the documents of each value that a search can be narrowed to.
#[derive(Default)]
pub(crate) struct FacetCounter<'a> {
    built_in: bool,
    tenants: KeyedMap<u32, u64>,
    statuses: KeyedMap<&'a str, u64>,
    categories: KeyedMap<&'a str, u64>,
    years: KeyedMap<u32, u64>,
    slots: Option<Vec<u32>>,
}

impl<'a> FacetCounter<'a> {
    pub(crate) fn new(wanted: &L0Counts) -> Self {
        let slots = wanted.slots.is_some().then(Vec::new);
        Self { built_in: wanted.built_in.is_some(), slots, ..Self::default() }
    }

    pub(crate) fn add(&mut self, doc: &'a DocInput, slot: u32) {
        if let Some(slots) = &mut self.slots {
            slots.push(slot);
            #[cfg(test)]
            L0_SLOTS_HIGH_WATER.set(L0_SLOTS_HIGH_WATER.get().max(slots.len()));
        }
        if self.built_in {
            *self.tenants.entry(doc.tenant_id).or_default() += 1;
            *self.statuses.entry(&doc.status).or_default() += 1;
            *self.categories.entry(&doc.category).or_default() += 1;
            *self.years.entry(doc.year).or_default() += 1;
        }
    }

    /// In order, without the documents that have no value.
    pub(crate) fn finish(self, out: &mut L0Counts, ticks: &Ticks<'_>) {
        fn sorted<K: Ord + Default, T>(
            counts: KeyedMap<K, u64>,
            own: impl Fn(K) -> T,
            ticks: &Ticks<'_>,
        ) -> Vec<(T, u64)> {
            let mut counts: Vec<(K, u64)> =
                counts.into_iter().filter(|(k, _)| *k != K::default()).collect();
            ticks.sort(&mut counts, |a, b| a.0.cmp(&b.0));
            counts.into_iter().map(|(k, n)| (own(k), n)).collect()
        }
        out.slots = self.slots;
        out.built_in = self.built_in.then(|| FacetCounts {
            tenants: sorted(self.tenants, |k| k, ticks),
            statuses: sorted(self.statuses, str::to_owned, ticks),
            categories: sorted(self.categories, str::to_owned, ticks),
            years: sorted(self.years, |k| k, ticks),
        });
    }
}

/// What a search asks of each document in one table.
pub(crate) struct Wanted<'a> {
    part: &'a L0Part<'a>,
    ticks: &'a Ticks<'a>,
    /// `None` when all are.
    live: Option<Live<'a>>,
    filter: TableFilter<'a>,
    excluded: Vec<bool>,
    field_mask: FieldMask,
    field_weights: Option<FieldWeights>,
}

impl<'a> Wanted<'a> {
    pub(crate) fn new(
        part: &'a L0Part<'a>,
        ticks: &'a Ticks<'a>,
        filter: &'a FilterSpec,
        exclude: L0Exclude<'_>,
        field_mask: FieldMask,
        field_weights: Option<FieldWeights>,
    ) -> Self {
        Self {
            part,
            ticks,
            live: (part.len() != part.docs.len()).then(|| part.live()),
            filter: TableFilter::new(part, filter, ticks),
            excluded: part.excluded(exclude),
            field_mask,
            field_weights: field_weights.map(FieldWeights::sanitized),
        }
    }

    #[expect(clippy::inline_always, reason = "a call for each document costs a tenth of a search")]
    #[inline(always)]
    pub(crate) fn allows(&self, place: u32) -> bool {
        !self.excluded.get(place as usize).is_some_and(|&excluded| excluded)
            && self.live.as_ref().is_none_or(|live| live.has(place))
            && self.filter.allows(self.part, place)
    }

    /// The places of the documents whose IDs the filter lists, for a search that reads `postings`, unless
    /// those are so few that asking about each takes less time.
    pub(crate) fn listed(&self, postings: u64) -> Option<&[u32]> {
        let ids = self.filter.filter?.id_filter.as_deref()?.ids.as_ref()?;
        if postings <= ids.len() as u64 / FIRST_IDS {
            return None;
        }
        self.filter.included_places(self.part)
    }

    /// The score of a word in a document, unless the document or the field it is in is not wanted.
    #[expect(clippy::inline_always, reason = "asked for each document in memory, and else a call")]
    #[inline(always)]
    fn score(&self, p: L0Posting, term_idf: f32) -> Option<f32> {
        self.score_as(p, term_idf, 0)
    }

    /// The same with `TYPED` for a document that has the word as typed, or else 0.
    #[expect(clippy::inline_always, reason = "the same")]
    #[inline(always)]
    fn score_as(&self, p: L0Posting, term_idf: f32, typed: u32) -> Option<f32> {
        let in_field =
            |field| self.part.places_of(&p, self.ticks).iter().any(|&at| at & 3 == field);
        let in_fields = match self.field_mask {
            FieldMask::All => true,
            FieldMask::TitleAndCode => p.packed_tf() & 1 != 0,
            FieldMask::Title => p.packed_tf() & 2 != 0,
            FieldMask::Heading => p.packed_tf() & 4 != 0,
            FieldMask::Code => in_field(1),
            FieldMask::Body => in_field(2),
        };
        if !in_fields || !self.allows(p.local_idx()) {
            return None;
        }
        let Some(weights) = self.field_weights else {
            return Some(bm25f_score_from_qtf(term_idf, p.packed_tf() | typed));
        };
        let (title, code, body, heading) = count_field_tfs(self.part.places_of(&p, self.ticks));
        let score = bm25f_weighted_score(term_idf, title, code, body, heading, weights);
        (score > 0.0).then(|| score + typed_gain(term_idf, typed))
    }

    /// The score of a document for all `lists`, after a look at its text for the words as they were typed.
    /// `at` says where the word of each list is in what `TypedWords::found` gives.
    // Apart, so that the loop over the documents stays small for a search without such words.
    #[inline(never)]
    fn score_typed(
        &self,
        place: u32,
        lists: &[Rest<'_>],
        typed: &TypedWords,
        at: &[Option<usize>],
    ) -> f32 {
        self.ticks.tick(READ_STEPS);
        let doc = &self.part.docs[place as usize].doc;
        let found = typed.found([&doc.title, &doc.code, &doc.body, &doc.heading]);
        let of = |(&(list, idf), at): (&Rest<'_>, &Option<usize>)| {
            let here = list.binary_search_by_key(&place, |p| p.local_idx()).ok()?;
            let is_typed = at.is_some_and(|at| found >> at & 1 != 0);
            self.score_as(list[here], idf, if is_typed { TYPED } else { 0 })
        };
        lists.iter().zip(at).filter_map(of).sum()
    }
}

/// What the text of a document counts as when it is read for the words as they were typed.
const READ_STEPS: u32 = 64;
/// More than what rounding can add to a sum of scores.
const SLACK: f32 = 1.000_01;

/// Up to this many postings in all are sorted in less time than a `ScoreWindow` takes to make.
const FEW_POSTINGS: usize = 64;

/// The rest of a word's list, and the weight of the word.
type Rest<'a> = (&'a [L0Posting], f32);

/// The first place of the window that holds the next document of any list.
fn next_window<'a>(lists: impl Iterator<Item = &'a Rest<'a>>) -> Option<u32> {
    let next = lists.map(|(list, _)| list.first().map_or(u32::MAX, |p| p.local_idx()));
    ScoreWindow::next_base(next, u32::MAX)
}

/// Takes the postings of the window that starts at `base` from a list.
fn take_window<'a>(list: &mut Rest<'a>, base: u32) -> &'a [L0Posting] {
    let (here, rest) =
        list.0.split_at(list.0.partition_point(|p| p.local_idx() <= base + WINDOW_LAST));
    list.0 = rest;
    here
}

/// What a write or a frame of the WAL does.
enum Change {
    /// The document, and how many words its title, code, body and heading have.
    Upsert(Arc<DocInput>, [u16; 4]),
    Delete(u64),
}

/// Changes that one thread has prepared for `L0Inner`. A group of documents shares its words, so that each
/// is looked up in the table once and not for every document.
struct Prepared {
    changes: Vec<Change>,
    words: Words,
    /// The own fields of the documents in `changes`.
    own: Table,
}

/// The words of a group of documents. Words and stems are ranges of one string, because most of them are
/// in the index already and need no copy.
#[derive(Default)]
struct Words {
    text: String,
    /// Each different word, its stem, and whether it is in a title or code.
    surfaces: Vec<PreparedWord>,
    stems: Vec<Range<usize>>,
    /// In order of the stem, then of the document: both their numbers, and the posting for the first
    /// document of an empty table.
    postings: Vec<(u32, u32, L0Posting)>,
    /// As in `L0Inner`.
    positions: Vec<u32>,
    /// Whether any document in this group had non-empty heading text.
    has_heading: bool,
}

/// How many documents each thread prepares at a time.
fn group_size(docs: usize) -> usize {
    (docs / (2 * crate::default_threads())).clamp(16, 256)
}

struct PreparedWord {
    word: Range<usize>,
    stem: usize,
    marks: u8,
}

/// The number of `word` among those counted so far, or `Err` with the key to add it under.
#[inline]
fn number_of<'a>(
    numbers: &FxHashMap<u64, usize>,
    hash: &KeyedState,
    word: &str,
    nth: impl Fn(usize) -> &'a str,
) -> Result<usize, u64> {
    let mut key = hash_of(hash, word.as_bytes());
    while let Some(&n) = numbers.get(&key) {
        if nth(n) == word {
            return Ok(n);
        }
        key = key.wrapping_add(1);
    }
    Err(key)
}

/// Prepares documents one after another.
struct Group<'a> {
    schema: &'a IndexSchema,
    avgdl: [f32; 4],
    analyzer: Analyzer,
    word_numbers: FxHashMap<u64, usize>,
    stem_numbers: FxHashMap<u64, usize>,
    hash: KeyedState,
    /// Of each word of a document, the number of its stem above its position. One list, because one for
    /// each stem would take many small pieces of memory.
    found: Vec<u64>,
    docs: u32,
    changes: Vec<Change>,
    words: Words,
    own: Table,
}

impl<'a> Group<'a> {
    /// `bytes` is how much text will come.
    fn new(schema: &'a IndexSchema, avgdl: [f32; 4], bytes: usize) -> Self {
        // Room for the words of a short text. A long one repeats most of its words.
        let bytes = bytes.min(4096);
        let words = bytes / 8;
        Self {
            schema,
            avgdl,
            analyzer: Analyzer::new(schema.language),
            word_numbers: FxHashMap::with_capacity_and_hasher(words, FxBuildHasher),
            stem_numbers: FxHashMap::with_capacity_and_hasher(words, FxBuildHasher),
            hash: KeyedState::default(),
            found: Vec::with_capacity(bytes / 6),
            docs: 0,
            changes: Vec::new(),
            own: Table::default(),
            words: Words {
                text: String::with_capacity(bytes),
                surfaces: Vec::with_capacity(words),
                stems: Vec::with_capacity(words),
                postings: Vec::with_capacity(words),
                positions: Vec::with_capacity(words),
                has_heading: false,
            },
        }
    }

    /// Leaves out own fields that cannot be read, and says so.
    fn add(&mut self, doc: DocInput) -> std::io::Result<()> {
        let has_own = !self.schema.fields.own.is_empty();
        let own = if has_own {
            let extra = Extras::read(&doc.extra);
            let read = self.own.push(
                self.schema,
                [&doc.title, &doc.code, &doc.body, &doc.heading],
                &extra,
            );
            self.own.keep_key();
            read
        } else {
            Ok(())
        };
        self.add_text(doc);
        own
    }

    /// Apart from `add`: with own fields in the same function, the loop over the words is slower.
    #[inline(never)]
    fn add_text(&mut self, doc: DocInput) {
        let Self { analyzer, word_numbers, stem_numbers, hash, found, .. } = self;
        let Words { text, surfaces, stems, postings, positions, has_heading: group_has_heading } =
            &mut self.words;
        found.clear();
        let mut field_lens = [0u16; 4];
        let has_heading = !doc.heading.is_empty();
        *group_has_heading |= has_heading;
        let fields: &[(&str, u8)] = if has_heading {
            &[
                (&doc.title, IN_TITLE_CODE),
                (&doc.code, IN_TITLE_CODE),
                (&doc.body, 0),
                (&doc.heading, IN_HEADING),
            ]
        } else {
            &[(&doc.title, IN_TITLE_CODE), (&doc.code, IN_TITLE_CODE), (&doc.body, 0)]
        };
        for (field_idx, &(field, of_field)) in fields.iter().enumerate() {
            if field.is_empty() {
                continue;
            }
            let mut field_len = 0u16;
            let mut add = |word: &str, p: u32, marks: u8| {
                field_len = field_len.saturating_add(1);
                let known =
                    number_of(word_numbers, hash, word, |n| &text[surfaces[n].word.clone()]);
                let number = known.unwrap_or_else(|key| {
                    let start = text.len();
                    text.push_str(word);
                    let word_range = start..text.len();
                    let stem = analyzer.with_stem_lower(word, |stem| {
                        let known =
                            number_of(stem_numbers, hash, stem, |n| &text[stems[n].clone()]);
                        known.unwrap_or_else(|key| {
                            let range = if stem == word {
                                word_range.clone()
                            } else {
                                text.push_str(stem);
                                word_range.end..text.len()
                            };
                            stem_numbers.insert(key, stems.len());
                            stems.push(range);
                            stems.len() - 1
                        })
                    });
                    word_numbers.insert(key, surfaces.len());
                    surfaces.push(PreparedWord { word: word_range, stem, marks: 0 });
                    surfaces.len() - 1
                });
                let surface = &mut surfaces[number];
                surface.marks |= marks;
                found.push((surface.stem as u64) << 32 | u64::from((p << 2) | (field_idx as u32)));
            };
            Analyzer::tokenize_raw_lower_packed(field, |word, p, written| {
                let accented = written.is_some_and(|text| has_accents(text, word));
                add(word, p, of_field | if accented { HAS_ACCENTS } else { 0 });
            });
            field_lens[field_idx] = field_len;
        }

        found.sort_unstable();
        let norm_t = (1.0 - B_TITLE
            + B_TITLE * (f32::from(field_lens[0]) / self.avgdl[0].max(1.0)))
        .max(0.1);
        let norm_c =
            (1.0 - B_CODE + B_CODE * (f32::from(field_lens[1]) / self.avgdl[1].max(1.0))).max(0.1);
        let norm_b =
            (1.0 - B_BODY + B_BODY * (f32::from(field_lens[2]) / self.avgdl[2].max(1.0))).max(0.1);
        // Precompute exact single-occurrence packed_tf per field once per document so the ~75% of
        // (doc, stem) postings with tf == 1 skip per-term float division and `quantize_pseudo_tf`.
        let w = self.schema.fields.weights;
        let qtf_single = [
            if field_lens[0] > 0 { (quantize_pseudo_tf(w.title / norm_t) << 3) | 3 } else { 0 },
            if field_lens[1] > 0 { (quantize_pseudo_tf(w.code / norm_c) << 3) | 1 } else { 0 },
            if field_lens[2] > 0 { quantize_pseudo_tf(w.body / norm_b) << 3 } else { 0 },
            if field_lens[3] > 0 {
                let norm_h = (1.0 - B_HEADING
                    + B_HEADING * (f32::from(field_lens[3]) / self.avgdl[3].max(1.0)))
                .max(0.1);
                (quantize_pseudo_tf(w.heading / norm_h) << 3) | 4
            } else {
                0
            },
        ];
        for found in found.chunk_by(|a, b| a >> 32 == b >> 32) {
            let (packed_tf, at) = if let &[only] = found {
                let pos = only as u32;
                let packed_tf = qtf_single[(pos & 3) as usize];
                let at = if pos & L0Posting::MANY == 0 {
                    pos
                } else {
                    let at = positions.len() as u32;
                    positions.push(1);
                    positions.push(pos);
                    at | L0Posting::MANY
                };
                (packed_tf, at)
            } else {
                let mut tfs = [0u32; 4];
                for f in found {
                    tfs[(f & 3) as usize] += 1;
                }
                let packed_tf = if tfs[3] == 0 {
                    pack_bm25f_tf_3_norms(
                        self.schema,
                        tfs[0].min(u32::from(u16::MAX)),
                        tfs[1].min(u32::from(u16::MAX)),
                        tfs[2].min(u32::from(u16::MAX)),
                        norm_t,
                        norm_c,
                        norm_b,
                    )
                } else {
                    let [title, code, body, heading] = tfs.map(|n| n.min(u32::from(u16::MAX)));
                    pack_bm25f_tf(
                        self.schema,
                        title,
                        code,
                        body,
                        heading,
                        f32::from(field_lens[0]),
                        f32::from(field_lens[1]),
                        f32::from(field_lens[2]),
                        f32::from(field_lens[3]),
                        self.avgdl[0],
                        self.avgdl[1],
                        self.avgdl[2],
                        self.avgdl[3],
                    )
                };
                let at = positions.len() as u32;
                positions.push(found.len() as u32);
                positions.extend(found.iter().map(|&f| f as u32));
                (packed_tf, at | L0Posting::MANY)
            };
            let posting = L0Posting { place_and_tf: packed_tf, at };
            postings.push(((found[0] >> 32) as u32, self.docs, posting));
        }
        self.docs += 1;
        self.changes.push(Change::Upsert(Arc::new(doc), field_lens));
    }

    fn finish(mut self) -> Prepared {
        // Each document appends postings with strictly increasing `doc` (`0, 1, ...`), so a
        // stable O(N) counting sort by dense `stem` (`0..stems.len()`) preserves `(stem, doc)`
        // order without O(N log N) comparison sorting.
        let n_stems = self.words.stems.len();
        let n_postings = self.words.postings.len();
        if n_postings >= 64 && n_stems <= n_postings * 2 {
            let mut offsets = vec![0usize; n_stems];
            for &(stem, _, _) in &self.words.postings {
                offsets[stem as usize] += 1;
            }
            let mut sum = 0usize;
            for count in &mut offsets {
                let c = *count;
                *count = sum;
                sum += c;
            }
            let mut sorted = vec![(0u32, 0u32, L0Posting { place_and_tf: 0, at: 0 }); n_postings];
            for entry in self.words.postings {
                let dst = &mut offsets[entry.0 as usize];
                sorted[*dst] = entry;
                *dst += 1;
            }
            self.words.postings = sorted;
        } else {
            self.words.postings.sort_unstable_by_key(|&(stem, doc, _)| (stem, doc));
        }
        Prepared { changes: self.changes, words: self.words, own: self.own }
    }
}

/// Puts a document into the table, all but its words. Returns its place.
fn add_doc(table: &mut L0Inner, doc: Arc<DocInput>, lengths: [u16; 4]) -> u32 {
    let local_idx = table.docs.len() as u32;
    if (local_idx as usize) >= MAX_L0_SLOTS {
        slot_overflow(local_idx);
    }
    let before = table.id_to_local.insert(doc.id, local_idx).unwrap_or(NONE);
    if before != NONE {
        table.retire(before);
    }
    table.live += 1;
    *table.customers.entry(doc.tenant_id).or_default() += 1;
    table.customer_of.push(doc.tenant_id);
    table.docs.push(L0Doc { doc, gone: LIVE, before });
    for (sum, n) in table.lengths.iter_mut().zip(lengths) {
        *sum += u64::from(n);
    }
    local_idx
}

/// From how many documents on a second thread saves more than its start costs.
const DOCS_FOR_TWO_THREADS: usize = 256;

/// Puts the words of documents into the table. With many documents on two threads, as the words and
/// the postings are apart and take about as long.
fn add_words(table: &mut L0Inner, new: &[(Vec<u32>, Words)]) {
    let L0Inner { surfaces, postings, positions, changes, .. } = table;
    let change = *changes;
    if new.iter().map(|(places, _)| places.len()).sum::<usize>() < DOCS_FOR_TWO_THREADS {
        add_surfaces(surfaces, new, change);
        add_postings(postings, positions, new);
        return;
    }
    // Not a thread of the pool: while it waits, it could take up a search that waits for this table.
    let started = std::thread::scope(|s| {
        let other =
            std::thread::Builder::new().spawn_scoped(s, || add_surfaces(surfaces, new, change));
        add_postings(postings, positions, new);
        other.is_ok()
    });
    if !started {
        add_surfaces(surfaces, new, change);
    }
}

fn add_surfaces(surfaces: &mut Surfaces, new: &[(Vec<u32>, Words)], change: u32) {
    for (_, Words { text, surfaces: words, stems, has_heading, .. }) in new {
        if *has_heading {
            for PreparedWord { word, stem, marks } in words {
                let titled = if marks & IN_TITLE_CODE != 0 { change } else { LIVE };
                let headed = if marks & IN_HEADING != 0 { change } else { LIVE };
                surfaces.add(
                    &text[word.clone()],
                    &text[stems[*stem].clone()],
                    titled,
                    headed,
                    marks & HAS_ACCENTS != 0,
                );
            }
        } else {
            for PreparedWord { word, stem, marks } in words {
                let titled = if marks & IN_TITLE_CODE != 0 { change } else { LIVE };
                surfaces.add(
                    &text[word.clone()],
                    &text[stems[*stem].clone()],
                    titled,
                    LIVE,
                    marks & HAS_ACCENTS != 0,
                );
            }
        }
    }
}

/// A list this long grows by a quarter and not to twice its size. The long ones take most of the memory.
const GROW_BY_A_QUARTER_FROM: usize = 1_024;

fn add_postings(
    lists: &mut KeyedMap<String, Vec<L0Posting>>,
    positions: &mut Vec<u32>,
    new: &[(Vec<u32>, Words)],
) {
    for (places, words) in new {
        if let Some(&bad) = places.iter().find(|&&p| (p as usize) >= MAX_L0_SLOTS) {
            slot_overflow(bad);
        }
        let base = positions.len() as u32;
        positions.extend_from_slice(&words.positions);
        for new in words.postings.chunk_by(|a, b| a.0 == b.0) {
            let moved = new.iter().map(|(_, doc, p)| p.moved_in_range(places[*doc as usize], base));
            let stem = &words.text[words.stems[new[0].0 as usize].clone()];
            if let Some(list) = lists.get_mut(stem) {
                let len = list.len() + new.len();
                if len > list.capacity() && len > GROW_BY_A_QUARTER_FROM {
                    list.reserve_exact(new.len() + len / 4);
                }
                list.extend(moved);
            } else {
                lists.insert(stem.to_owned(), moved.collect());
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    /// How many places this thread has counted.
    pub(crate) static COUNTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Counts `(tf_title, tf_code, tf_body, tf_heading)` directly from `(pos << 2) | field` positions.
#[inline]
pub fn count_field_tfs(positions: &[u32]) -> (u32, u32, u32, u32) {
    #[cfg(test)]
    COUNTED.set(COUNTED.get() + positions.len());
    let mut t = 0u32;
    let mut c = 0u32;
    let mut b = 0u32;
    let mut h = 0u32;
    for &ep in positions {
        match ep & 3 {
            0 => t += 1,
            1 => c += 1,
            2 => b += 1,
            _ => h += 1,
        }
    }
    (t, c, b, h)
}

/// Computes BM25F score with query-time per-field weights `fw`.
#[inline]
pub fn bm25f_weighted_score(
    term_idf: f32,
    tf_t: u32,
    tf_c: u32,
    tf_b: u32,
    tf_h: u32,
    fw: FieldWeights,
) -> f32 {
    let wt = if fw.title.is_finite() && fw.title > 0.0 { fw.title } else { 0.0 };
    let wc = if fw.code.is_finite() && fw.code > 0.0 { fw.code } else { 0.0 };
    let wb = if fw.body.is_finite() && fw.body > 0.0 { fw.body } else { 0.0 };
    let wh = if fw.heading.is_finite() && fw.heading > 0.0 { fw.heading } else { 0.0 };
    // In double precision, where no weight and count can overflow: a larger count must never score
    // less.
    let wtf = f64::from(wt) * f64::from(tf_t)
        + f64::from(wc) * f64::from(tf_c)
        + f64::from(wb) * f64::from(tf_b)
        + f64::from(wh) * f64::from(tf_h);
    if wtf > 0.0 {
        // Each step only grows with `wtf`, and so does its rounding, so bounds taken from the
        // largest counts hold.
        term_idf * (2.2 / (1.0 + 1.2 / wtf)) as f32
    } else {
        0.0
    }
}

/// Whether the words of a phrase stand together at these places, with at most `slop` words in between: whether
/// they do so in the title, and the first such place in the body (logical token position).
#[expect(clippy::inline_always, reason = "with several callers it is a call in each")]
#[inline(always)]
pub(crate) fn find_phrase(
    places: &[&[u32]],
    slop: u32,
    cjk_cont: &[bool],
    ticks: &Ticks<'_>,
) -> Option<(bool, Option<u32>)> {
    if places[0].len() * places.len() <= TURNS {
        return if slop == 0 {
            match_exact_phrase(places, cjk_cont)
        } else {
            match_phrase_with_slop(places, cjk_cont, slop)
        };
    }
    find_in_long(places, slop, cjk_cont, ticks)
}

/// The same in a long document, a part of the places of one word at a time.
#[cold]
#[inline(never)]
fn find_in_long(
    places: &[&[u32]],
    slop: u32,
    cjk_cont: &[bool],
    ticks: &Ticks<'_>,
) -> Option<(bool, Option<u32>)> {
    let lead = if slop == 0 { shortest(places) } else { 0 };
    let mut found: Option<(bool, Option<u32>)> = None;
    let mut part = places.to_vec();
    for few in places[lead].chunks((TURNS / places.len()).max(1)) {
        ticks.look();
        part[lead] = few;
        if let Some((in_title, first)) = match_phrase_with_slop(&part, cjk_cont, slop) {
            let before = found.unwrap_or_default();
            found = Some((before.0 || in_title, before.1.or(first)));
        }
        if let Some((true, Some(_))) = found {
            break;
        }
    }
    found
}

/// Phrase matcher supporting optional ordered token slop (`max_slop == 0` delegates directly to
/// `match_exact_phrase` with zero overhead). Returns `Some((matched_in_title, first_body_pos))`.
#[inline]
fn match_phrase_with_slop(
    term_positions: &[&[u32]],
    cjk_cont: &[bool],
    max_slop: u32,
) -> Option<(bool, Option<u32>)> {
    let max_slop = max_slop.min(32);
    if max_slop == 0 || term_positions.len() <= 1 {
        return match_exact_phrase(term_positions, cjk_cont);
    }
    let n = term_positions.len() as u32;
    let mut matched = false;
    let mut in_title = false;
    let mut first_body = None;

    for &p0_enc in term_positions[0] {
        let field = p0_enc & 3;
        if matched
            && ((field == 0 && in_title)
                || (field == 2 && first_body.is_some())
                || field == 1
                || field == 3)
        {
            continue;
        }
        let start_pos = p0_enc >> 4;
        let max_end_pos = start_pos.saturating_add(n - 1).saturating_add(max_slop);
        let mut prev_pos = start_pos;
        let mut ok = true;
        for &plist in &term_positions[1..] {
            let min_target = ((prev_pos + 1) << 4) | field;
            let idx = plist.partition_point(|&v| v < min_target);
            if idx >= plist.len() {
                ok = false;
                break;
            }
            let cand = plist[idx];
            if (cand & 3) == field {
                let np = cand >> 4;
                if np > max_end_pos {
                    ok = false;
                    break;
                }
                prev_pos = np;
            } else {
                // Other fields are interleaved in sorted `(pos << 4) | (cont_next << 3) | (cont_prev << 2) | field` order;
                // scan ahead within the tiny `[prev_pos + 1 ..= max_end_pos]` window for `field`.
                let mut found = None;
                let max_enc = (max_end_pos << 4) | 15;
                for &v in &plist[idx..] {
                    if v > max_enc {
                        break;
                    }
                    if (v & 3) == field && (v >> 4) > prev_pos {
                        found = Some(v >> 4);
                        break;
                    }
                }
                match found {
                    Some(np) if np <= max_end_pos => prev_pos = np,
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
        }
        if ok {
            matched = true;
            if field == 0 {
                in_title = true;
            } else if field == 2 && first_body.is_none() {
                first_body = Some(start_pos);
            }
            if in_title && first_body.is_some() {
                break;
            }
        }
    }
    matched.then_some((in_title, first_body))
}

/// Single-pass exact consecutive phrase matcher over
/// `(logical_pos << 4) | (cont_next << 3) | (cont_prev << 2) | field_id` arrays.
/// Term `0` matches regardless of its continuation bits (so a phrase can match inside a longer
/// CJK run), while every term `i > 0` must match `cjk_cont[i]` (default `false`) on `cont_prev`
/// to distinguish contiguous overlapping CJK bigrams (`東京都`) from separated runs (`東京 京都`).
/// Returns `Some((matched_in_title, first_body_logical_pos))` if an exact phrase occurs in any field.
#[inline]
fn match_exact_phrase(term_positions: &[&[u32]], cjk_cont: &[bool]) -> Option<(bool, Option<u32>)> {
    if term_positions.is_empty() {
        return None;
    }
    if term_positions.len() == 1 {
        let mut any = false;
        let mut in_title = false;
        let mut first_body = None;
        for &p0 in term_positions[0] {
            any = true;
            match p0 & 3 {
                0 => in_title = true,
                2 if first_body.is_none() => first_body = Some(p0 >> 4),
                _ => {}
            }
            if in_title && first_body.is_some() {
                break;
            }
        }
        return any.then_some((in_title, first_body));
    }

    // Drive matching from the shortest position list to minimize binary searches.
    let drive_idx = shortest(term_positions);
    if term_positions[drive_idx].is_empty() {
        return None;
    }

    let mut matched = false;
    let mut in_title = false;
    let mut first_body = None;
    let drive_off = drive_idx as u32;
    let drive_want_cont =
        (drive_idx > 0).then(|| cjk_cont.get(drive_idx).copied().unwrap_or(false));
    for &pd in term_positions[drive_idx] {
        if let Some(want) = drive_want_cont {
            if (((pd >> 2) & 1) != 0) != want {
                continue;
            }
        }
        let field = pd & 3;
        if matched
            && ((field == 0 && in_title)
                || (field == 2 && first_body.is_some())
                || field == 1
                || field == 3)
        {
            continue;
        }
        let pos_d = pd >> 4;
        if pos_d < drive_off {
            continue;
        }
        let base_pos = pos_d - drive_off;
        let mut ok = true;
        for (offset, pos_list) in term_positions.iter().enumerate() {
            if offset == drive_idx {
                continue;
            }
            let target_pos = base_pos + offset as u32;
            let hit = if offset == 0 {
                contains_sorted_any_cont(pos_list, target_pos, field)
            } else {
                let want = cjk_cont.get(offset).copied().unwrap_or(false);
                contains_sorted_with_cont(pos_list, target_pos, want, field)
            };
            if !hit {
                ok = false;
                break;
            }
        }
        if ok {
            matched = true;
            if field == 0 {
                in_title = true;
            } else if field == 2 && first_body.is_none() {
                first_body = Some(base_pos);
            }
            if in_title && first_body.is_some() {
                break;
            }
        }
    }
    matched.then_some((in_title, first_body))
}

/// Exact consecutive phrase matcher for CJK `prefer_exact` prefixes that also detects whether any
/// occurrence ends the contiguous run (`cont_next == 0`, bit 3 clear) so complete compounds like
/// `東京都 案内` rank ahead of extensions like `東京都市`.
/// Returns `Some((in_title, exact_end))`.
#[cold]
#[inline(never)]
pub(crate) fn find_phrase_exact_end(
    term_positions: &[&[u32]],
    cjk_cont: &[bool],
    ticks: &Ticks<'_>,
) -> Option<(bool, bool)> {
    if term_positions.is_empty() {
        return None;
    }
    if term_positions.len() == 1 {
        let mut any = false;
        let mut any_in_title = false;
        let mut any_exact = false;
        let mut exact_in_title = false;
        for (n, &p0) in term_positions[0].iter().enumerate() {
            if n & 1023 == 1023 {
                ticks.look();
            }
            any = true;
            let in_title = matches!(p0 & 3, 0);
            let is_exact = (p0 & 8) == 0;
            any_in_title |= in_title;
            any_exact |= is_exact;
            exact_in_title |= is_exact && in_title;
            if exact_in_title {
                break;
            }
        }
        return any.then_some((if any_exact { exact_in_title } else { any_in_title }, any_exact));
    }

    let drive_idx = shortest(term_positions);
    if term_positions[drive_idx].is_empty() {
        return None;
    }
    let last_idx = term_positions.len() - 1;
    let drive_off = drive_idx as u32;
    let drive_want_cont =
        (drive_idx > 0).then(|| cjk_cont.get(drive_idx).copied().unwrap_or(false));

    let mut any_matched = false;
    let mut any_in_title = false;
    let mut any_exact = false;
    let mut exact_in_title = false;

    for (n, &pd) in term_positions[drive_idx].iter().enumerate() {
        if n & 255 == 255 {
            ticks.look();
        }
        if let Some(want) = drive_want_cont {
            if (((pd >> 2) & 1) != 0) != want {
                continue;
            }
        }
        let field = pd & 3;
        let pos_d = pd >> 4;
        if pos_d < drive_off {
            continue;
        }
        let base_pos = pos_d - drive_off;
        let mut ok = true;
        let mut is_exact_end = (pd & 8) == 0;
        for (offset, pos_list) in term_positions.iter().enumerate() {
            if offset == drive_idx {
                continue;
            }
            let target_pos = base_pos + offset as u32;
            if offset == last_idx {
                let want = cjk_cont.get(offset).copied().unwrap_or(false);
                if let Some(end_exact) =
                    contains_sorted_exact_end(pos_list, target_pos, want, field)
                {
                    is_exact_end = end_exact;
                } else {
                    ok = false;
                    break;
                }
            } else {
                let hit = if offset == 0 {
                    contains_sorted_any_cont(pos_list, target_pos, field)
                } else {
                    let want = cjk_cont.get(offset).copied().unwrap_or(false);
                    contains_sorted_with_cont(pos_list, target_pos, want, field)
                };
                if !hit {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            any_matched = true;
            let in_title = field == 0;
            any_in_title |= in_title;
            any_exact |= is_exact_end;
            exact_in_title |= is_exact_end && in_title;
            if exact_in_title {
                break;
            }
        }
    }

    any_matched.then_some((if any_exact { exact_in_title } else { any_in_title }, any_exact))
}

/// The number of the first of the shortest lists.
#[inline]
fn shortest(lists: &[&[u32]]) -> usize {
    let mut shortest = 0;
    for (i, list) in lists.iter().enumerate().skip(1) {
        if list.len() < lists[shortest].len() {
            shortest = i;
        }
    }
    shortest
}

/// Fast membership check in a sorted list (linear scan avoids binary-search branch
/// misprediction on the ~95% of short lists with `<= 8` entries).
#[inline]
fn contains_sorted(slice: &[u32], target: u32) -> bool {
    if slice.len() <= 8 {
        for &v in slice {
            if v >= target {
                return v == target;
            }
        }
        false
    } else {
        slice.binary_search(&target).is_ok()
    }
}

/// Membership check for logical position `pos`, `cont_prev == want`, and `field` regardless of
/// `cont_next` (bit 3).
#[inline]
fn contains_sorted_with_cont(slice: &[u32], pos: u32, want: bool, field: u32) -> bool {
    let t0 = (pos << 4) | (u32::from(want) << 2) | field;
    let t1 = t0 | 8;
    if slice.len() <= 8 {
        for &v in slice {
            if v == t0 || v == t1 {
                return true;
            }
            if v > t1 {
                return false;
            }
        }
        false
    } else {
        let idx = slice.partition_point(|&v| v < t0);
        for &v in &slice[idx..] {
            if v == t0 || v == t1 {
                return true;
            }
            if v > t1 {
                return false;
            }
        }
        false
    }
}

/// Like `contains_sorted_with_cont`, returning `Some(true)` if an exact-end occurrence
/// (`cont_next == 0`) exists at `(pos, want, field)`, `Some(false)` if only a continuing
/// occurrence (`cont_next == 1`) exists, or `None` if absent.
#[inline]
fn contains_sorted_exact_end(slice: &[u32], pos: u32, want: bool, field: u32) -> Option<bool> {
    let t0 = (pos << 4) | (u32::from(want) << 2) | field;
    let t1 = t0 | 8;
    let iter = if slice.len() <= 8 {
        slice
    } else {
        let idx = slice.partition_point(|&v| v < t0);
        &slice[idx..]
    };
    let mut found_cont = false;
    for &v in iter {
        if v == t0 {
            return Some(true);
        }
        if v == t1 {
            found_cont = true;
        } else if v > t1 {
            break;
        }
    }
    found_cont.then_some(false)
}

/// Membership check for logical position `pos` and `field` with any `cont_prev`/`cont_next` bits.
#[inline]
fn contains_sorted_any_cont(slice: &[u32], pos: u32, field: u32) -> bool {
    const CONT_MASK: u32 = 0b1100;
    let t0 = (pos << 4) | field;
    let t_max = t0 | CONT_MASK;
    if slice.len() <= 8 {
        for &v in slice {
            if (v & !CONT_MASK) == t0 {
                return true;
            }
            if v > t_max {
                return false;
            }
        }
        false
    } else {
        let idx = slice.partition_point(|&v| v < t0);
        for &v in &slice[idx..] {
            if (v & !CONT_MASK) == t0 {
                return true;
            }
            if v > t_max {
                return false;
            }
        }
        false
    }
}

/// Fast pairwise adjacency check (`pos_a + delta == pos_b` in the same field) used to prune
/// non-adjacent phrase candidates before decompressing remaining terms' position blocks. A long list
/// is left to `find_phrase`, which looks at the clock.
#[inline]
pub(crate) fn has_pair_at_delta(
    pos_a: &[u32],
    pos_b: &[u32],
    delta: i32,
    cont_b: Option<bool>,
) -> bool {
    if pos_a.len() > TURNS {
        return true;
    }
    for &pa in pos_a {
        let field = pa & 3;
        let p = pa >> 4;
        let target_p = if delta >= 0 {
            p.saturating_add(delta as u32)
        } else {
            let sub = delta.unsigned_abs();
            if p < sub {
                continue;
            }
            p - sub
        };
        let found = match cont_b {
            Some(want) => contains_sorted_with_cont(pos_b, target_p, want, field),
            None => contains_sorted_any_cont(pos_b, target_p, field),
        };
        if found {
            return true;
        }
    }
    false
}

/// Register-only 2-term proximity merge (zero stack arrays; hot path for 2-term OR and AND).
#[expect(clippy::inline_always, reason = "with two callers it is a call in the hot one")]
#[inline(always)]
fn best_weighted_proximity_2(a: &[u32], b: &[u32], allowed_fields: u8) -> Option<f32> {
    #[inline(always)]
    fn scan_field(a: &[u32], b: &[u32], field: u32, fw: f32, best_factor: &mut f32) {
        if fw <= *best_factor {
            return;
        }
        let mut ia = 0usize;
        while ia < a.len() && (a[ia] & 3) != field {
            ia += 1;
        }
        if ia >= a.len() {
            return;
        }
        let mut ib = 0usize;
        while ib < b.len() && (b[ib] & 3) != field {
            ib += 1;
        }
        if ib >= b.len() {
            return;
        }
        let mut min_span = u32::MAX;
        loop {
            let va = a[ia] >> 4;
            let vb = b[ib] >> 4;
            let span = va.abs_diff(vb) + 1;
            if span < min_span {
                min_span = span;
                if min_span <= 2 {
                    break;
                }
            }
            if va <= vb {
                ia += 1;
                while ia < a.len() && (a[ia] & 3) != field {
                    ia += 1;
                }
                if ia >= a.len() {
                    break;
                }
            } else {
                ib += 1;
                while ib < b.len() && (b[ib] & 3) != field {
                    ib += 1;
                }
                if ib >= b.len() {
                    break;
                }
            }
        }
        if min_span < u32::MAX {
            let slop = min_span.saturating_sub(2);
            let factor = fw / (1.0 + slop as f32);
            if factor > *best_factor {
                *best_factor = factor;
            }
        }
    }

    let mut best_factor = 0.0f32;
    if (allowed_fields & 0b0001) != 0 {
        scan_field(a, b, 0, 3.0, &mut best_factor);
        if best_factor >= 3.0 {
            return Some(best_factor);
        }
    }
    if (allowed_fields & 0b1000) != 0 {
        scan_field(a, b, 3, 2.5, &mut best_factor);
    }
    if (allowed_fields & 0b0010) != 0 {
        scan_field(a, b, 1, 2.0, &mut best_factor);
    }
    if (allowed_fields & 0b0100) != 0 {
        scan_field(a, b, 2, 1.0, &mut best_factor);
    }
    (best_factor > 0.0).then_some(best_factor)
}

/// The same with a look at the clock for each field.
#[cold]
#[inline(never)]
fn closest_in_long(a: &[u32], b: &[u32], allowed_fields: u8, ticks: &Ticks<'_>) -> Option<f32> {
    let in_field = |field: u8| {
        ticks.look();
        best_weighted_proximity_2(a, b, allowed_fields & (1 << field))
    };
    (0..4).filter_map(in_field).max_by(f32::total_cmp)
}

/// Internal field-masked proximity scorer (`bit 0 = title`, `bit 1 = code`, `bit 2 = body`, `bit 3 = heading`)
/// that skips fields ruled out by packed-TF flags and exits early on the maximum `3.0` title factor.
pub(crate) fn best_weighted_proximity_masked(
    term_positions: &[&[u32]],
    allowed_fields: u8,
    ticks: &Ticks<'_>,
) -> Option<f32> {
    let n = term_positions.len();
    if n == 2 {
        let (a, b) = (term_positions[0], term_positions[1]);
        if a.len() + b.len() <= LONG {
            return best_weighted_proximity_2(a, b, allowed_fields);
        }
        return closest_in_long(a, b, allowed_fields, ticks);
    }
    if !(2..=16).contains(&n) {
        return None;
    }
    let field_weights = [(0u32, 3.0f32), (3, 2.5), (1, 2.0), (2, 1.0)];
    let mut best_factor = 0.0f32;

    for (field, fw) in field_weights {
        if (allowed_fields & (1u8 << field)) == 0 || fw <= best_factor {
            continue;
        }
        let mut ptrs = [0usize; 16];
        let mut all_present = true;
        for (i, &pl) in term_positions.iter().enumerate() {
            if pl.len() > LONG {
                ticks.look();
            }
            let mut p = 0usize;
            while p < pl.len() && (pl[p] & 3) != field {
                p += 1;
            }
            if p >= pl.len() {
                all_present = false;
                break;
            }
            ptrs[i] = p;
        }
        if !all_present {
            continue;
        }

        let mut min_span = u32::MAX;
        for turn in 1usize.. {
            ticks.turn(turn);
            let mut min_val = u32::MAX;
            let mut max_val = 0u32;
            let mut min_i = 0usize;
            for (i, &pl) in term_positions.iter().enumerate() {
                let val = pl[ptrs[i]] >> 4;
                if val < min_val {
                    min_val = val;
                    min_i = i;
                }
                if val > max_val {
                    max_val = val;
                }
            }
            let span = max_val - min_val + 1;
            if span < min_span {
                min_span = span;
                if min_span == n as u32 {
                    break;
                }
            }
            let pl = term_positions[min_i];
            let mut next_p = ptrs[min_i] + 1;
            while next_p < pl.len() && (pl[next_p] & 3) != field {
                next_p += 1;
            }
            if next_p >= pl.len() {
                break;
            }
            ptrs[min_i] = next_p;
        }

        if min_span < u32::MAX {
            let slop = min_span.saturating_sub(n as u32);
            let factor = fw / (1.0 + slop as f32);
            if factor > best_factor {
                best_factor = factor;
                if best_factor >= 3.0 {
                    break;
                }
            }
        }
    }

    (best_factor > 0.0).then_some(best_factor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_reports_overlapping_lengths_and_keeps_the_next_delete() {
        let mut raw = Vec::new();
        for _ in 0..64 {
            raw.extend(256u32.to_le_bytes());
            raw.extend([0, 0, 0, 0, WAL_TAG_UPSERT, b'{']);
        }
        raw.extend(deletes(&[42], 0).unwrap().0);
        let logged = read_logged(&raw, Some(raw.len() as u64));
        assert_eq!(logged.docs.get(&42), Some(&None));
        assert!(logged.problems.iter().any(|p| p.contains("overlapping")));
    }

    /// Logs of earlier versions are read back, so the bytes of a frame are fixed.
    #[test]
    fn a_batch_writes_the_same_log_bytes_in_either_path() {
        let plain = DocInput { id: 7, title: "Zürich \"a\"\n".into(), ..DocInput::default() };
        let mapped =
            DocInput { key: "k-é".into(), extra: r#"{"price":1}"#.into(), ..plain.clone() };
        let json = r#"{"id":7,"tenant_id":0,"category":"","status":"","year":0,"code":"","title":"Zürich \"a\"\n","body":""}"#;
        let ext = format!(r#"{{"doc":{json},"key":"k-é","extra":"{{\"price\":1}}"}}"#);
        let pair = |last| {
            let mut pair = Vec::new();
            for (tag, payload) in [(0x81, json), (if last { 3 } else { 0x83 }, ext.as_str())] {
                let summed = [&[tag], payload.as_bytes()].concat();
                pair.extend((payload.len() as u32).to_le_bytes());
                pair.extend(crc32fast::hash(&summed).to_le_bytes());
                pair.extend(summed);
            }
            pair
        };
        let path = std::env::temp_dir().join(format!("talon_frames_{}.wal", std::process::id()));
        for pairs in [1, 40] {
            let _ = std::fs::remove_file(&path);
            let schema = IndexSchema::default();
            let (mem, ..) =
                L0Memtable::open_with_mode(Some(&path), true, u64::MAX, &schema, [1.0; 4]).unwrap();
            let docs = (0..pairs).flat_map(|_| [plain.clone(), mapped.clone()]).collect();
            mem.insert_batch(docs, &[], &schema, || Ok(())).unwrap();
            let wanted = [pair(false).repeat(pairs - 1), pair(true)].concat();
            assert!(std::fs::read(&path).unwrap() == wanted);
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn prepares_words_that_repeat_and_share_a_stem() {
        let doc = DocInput {
            id: 1,
            title: "Leaves, happy".into(),
            code: "LEAVE".into(),
            body: format!("leaving Zürich leaves happy{}", " a".repeat(70_000)),
            ..DocInput::default()
        };
        let schema = IndexSchema::default();
        let mut group = Group::new(&schema, [1.0; 4], 0);
        group.add(doc).unwrap();
        let p = group.finish().words;
        let of = |r: &Range<usize>| p.text[r.clone()].to_owned();
        let words: Vec<_> = p
            .surfaces
            .iter()
            .map(|s| (of(&s.word), of(&p.stems[s.stem]), s.marks & IN_TITLE_CODE != 0))
            .collect();
        let word = |w: &str, s: &str, title_code| (w.to_owned(), s.to_owned(), title_code);
        assert_eq!(
            words,
            [
                word("leaves", "leav", true),
                word("happy", "happi", true),
                word("leave", "leav", true),
                word("leaving", "leav", false),
                word("zurich", "zurich", false),
                word("a", "a", false),
            ]
        );
        let (title, code, body) = (0, 1, 2);
        let table = L0Inner { positions: p.positions.clone(), ..L0Inner::default() };
        let positions: Vec<_> = p
            .postings
            .iter()
            .map(|(s, _, at)| (of(&p.stems[*s as usize]), table.positions_of(at)))
            .collect();
        assert_eq!(positions[0].1, [title, code, body, (2 << 4) | body]);
        assert_eq!(positions[1].1, [(1 << 4) | title, (3 << 4) | body]);
        assert_eq!(positions[3].0, "a");
        assert_eq!(positions[3].1.len(), 70_000);
        assert_eq!(count_field_tfs(positions[0].1), (1, 1, 2, 0));
    }

    /// A large batch goes in on two threads, and its documents may replace each other.
    #[test]
    fn a_large_batch_gives_the_table_of_single_writes() {
        let doc = |i: u64| DocInput {
            id: i % 290,
            tenant_id: (i % 3) as u32,
            title: format!("Report number{i} leaves"),
            heading: format!("Section {}", i % 5),
            code: format!("RP-{}", i % 7),
            body: format!("leaving {} words word leave number{}", "again ".repeat(3), i / 2),
            ..DocInput::default()
        };
        let docs: Vec<DocInput> = (0..DOCS_FOR_TWO_THREADS as u64 + 100).map(doc).collect();
        let schema = IndexSchema::default();
        let (together, single) = (L0Memtable::empty([1.0; 4]), L0Memtable::empty([1.0; 4]));
        together.insert_batch(docs[..50].to_vec(), &[], &schema, || Ok(())).unwrap();
        together.insert_batch(docs[50..].to_vec(), &[], &schema, || Ok(())).unwrap();
        for d in docs {
            single.insert_batch(vec![d], &[], &schema, || Ok(())).unwrap();
        }
        let (a, b) = (together.fresh.inner.read(), single.fresh.inner.read());
        let words = |t: &L0Inner| -> std::collections::BTreeMap<String, (String, bool)> {
            let s = &t.surfaces;
            let word =
                |n| (s.word(n).to_owned(), (s.stem(n).to_owned(), s.words[n].titled != LIVE));
            (0..s.words.len()).map(word).collect()
        };
        assert_eq!(words(&a), words(&b));
        assert_eq!(a.surfaces.words.len(), words(&a).len());
        assert_eq!(a.id_to_local, b.id_to_local);
        assert_eq!((&a.customers, &a.customer_of), (&b.customers, &b.customer_of));
        assert_eq!(a.lengths, b.lengths);
        assert_eq!(a.postings.len(), b.postings.len());
        let read = |t: &L0Inner, stem: &str| -> Vec<(u32, u32, Vec<u32>)> {
            let list = t.postings[stem].iter();
            list.map(|p| (p.local_idx(), p.packed_tf(), t.positions_of(p).to_vec())).collect()
        };
        for stem in a.postings.keys() {
            assert_eq!(read(&a, stem), read(&b, stem), "{stem}");
        }
        assert!(a.postings["again"].len() > DOCS_FOR_TWO_THREADS);
    }

    #[test]
    fn tells_apart_words_whose_hashes_meet() {
        let words = ["one", "two", "three"];
        let (mut numbers, hash) = (FxHashMap::default(), &KeyedState::default());
        let Err(key) = number_of(&numbers, hash, "one", |n| words[n]) else { panic!("found one") };
        // As if the two others had the hash of the first.
        numbers.extend([(key, 1), (key.wrapping_add(1), 2)]);
        assert_eq!(number_of(&numbers, hash, "one", |n| words[n]), Err(key.wrapping_add(2)));
        numbers.insert(key.wrapping_add(2), 0);
        assert_eq!(number_of(&numbers, hash, "one", |n| words[n]), Ok(0));
    }

    #[test]
    fn each_table_has_hashes_of_its_own() {
        let keys = || {
            let mut words = Surfaces::default();
            for word in ["one", "two", "three"] {
                words.add(word, word, LIVE, LIVE, false);
            }
            let mut keys: Vec<u64> = words.numbers.keys().copied().collect();
            keys.sort_unstable();
            keys
        };
        assert_ne!(keys(), keys());
    }

    #[test]
    fn finds_words_by_their_letters() {
        let mut words = Surfaces::default();
        let all = ["leaving", "ing", "sleeve", "leave", "ingots", "zürich", "le", "singing"];
        for (i, word) in all.iter().enumerate() {
            words.add(
                word,
                word.get(..2).unwrap_or(word),
                if i % 2 == 0 { 0 } else { LIVE },
                if i % 3 == 0 { 0 } else { LIVE },
                false,
            );
            words.add(word, word.get(..2).unwrap_or(word), LIVE, LIVE, false);
        }
        let found = |letters| {
            words.with(letters, words.words.len()).map(|n| words.word(n)).collect::<Vec<_>>()
        };
        assert_eq!(found("ing"), ["leaving", "ing", "ingots", "singing"]);
        assert_eq!(found("\0ing"), ["ing", "ingots"]);
        assert_eq!(found("\0le"), ["leaving", "leave", "le"]);
        assert_eq!(found("ü"), ["zürich"]);
        assert_eq!(found("gi"), ["singing"]);
        assert!(words.with("ing", 1).eq([0]) && words.with("ing", 0).next().is_none());
        assert!(found("gin").len() == 1 && found("eves").is_empty() && found("xx").is_empty());
        let stems = |fields| {
            let (with, mut stems) = (words.with("ing", words.words.len()), Vec::new());
            words.stems_of(with, fields, 0, &mut |stem| stems.push(stem.to_owned()));
            stems
        };
        assert_eq!(stems(FieldMask::All), ["le", "in", "in", "si"]);
        // The others are only in a body.
        assert_eq!(stems(FieldMask::Title), ["le", "in"]);
    }

    #[test]
    fn wal_doc_json_matches_serde_json_byte_for_byte() {
        for heading in ["", "Section \"1\" \\ \n\t\x01 Heading"] {
            let doc = DocInput {
                id: 42,
                tenant_id: 7,
                category: "policy".into(),
                status: "active".into(),
                year: 2026,
                code: "POL-2026-000042".into(),
                title: "Title with \"quotes\" and \\slash".into(),
                heading: heading.into(),
                body: "Body line 1\nBody line 2\r\t\x08\x0c".into(),
                key: "k-42".into(),
                extra: r#"{"category":"policy","year":2026}"#.into(),
            };
            let mut fast = Vec::new();
            write_wal_doc_json(&mut fast, &doc);
            let expected = serde_json::to_vec(&doc).unwrap();
            assert_eq!(fast, expected);

            let mut fast_ext = Vec::new();
            fast_ext.extend_from_slice(b"{\"doc\":");
            write_wal_doc_json(&mut fast_ext, &doc);
            crate::answer::write_text(&mut fast_ext, ",\"key\":", &doc.key);
            crate::answer::write_text(&mut fast_ext, ",\"extra\":", &doc.extra);
            fast_ext.push(b'}');
            let expected_ext =
                serde_json::to_vec(&WalExtDoc { doc: &doc, key: &doc.key, extra: &doc.extra })
                    .unwrap();
            assert_eq!(fast_ext, expected_ext);
        }
    }

    #[test]
    fn l0_posting_slot_boundary_8388607_and_8388608() {
        let max_valid = (MAX_L0_SLOTS - 1) as u32;
        assert_eq!(max_valid, 8_388_607);
        let overflow = MAX_L0_SLOTS as u32;
        assert_eq!(overflow, 8_388_608);

        // Slot 8,388,607 round-trips without losing any of the 9 packed_tf bits.
        let p = L0Posting { place_and_tf: 0x1FF, at: 42 }.moved(max_valid, 0);
        assert_eq!(p.local_idx(), 8_388_607);
        assert_eq!(p.packed_tf(), 0x1FF);

        // Slot 8,388,608 must panic even in release builds rather than wrapping to slot 0.
        let res = std::panic::catch_unwind(|| {
            let _ = L0Posting { place_and_tf: 0x1FF, at: 42 }.moved(overflow, 0);
        });
        assert!(res.is_err(), "expected slot 8_388_608 to panic instead of wrapping");

        // End-to-end insert_batch enforces capacity before touching WAL or mutating memtable.
        let path = std::env::temp_dir().join(format!("talon_slot_cap_{}.wal", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let schema = IndexSchema::default();
        let (mem, ..) =
            L0Memtable::open_with_mode(Some(&path), true, u64::MAX, &schema, [1.0; 4]).unwrap();

        // Pre-fill fresh.docs to 8,388,607 dummy slots (shared Arc -> ~128 MiB, fast).
        let dummy = Arc::new(DocInput::default());
        {
            let mut inner = mem.fresh.inner.write();
            inner.docs.reserve_exact(MAX_L0_SLOTS);
            inner.docs.resize_with(MAX_L0_SLOTS - 1, || L0Doc {
                doc: Arc::clone(&dummy),
                gone: LIVE,
                before: NONE,
            });
            inner.customer_of.resize(MAX_L0_SLOTS - 1, 0);
        }

        // Adding 2 docs would require 8,388,609 slots -> rejected atomically with WAL untouched.
        let err = mem
            .insert_batch(
                vec![
                    DocInput { id: 1, title: "alpha".into(), ..DocInput::default() },
                    DocInput { id: 2, title: "beta".into(), ..DocInput::default() },
                ],
                &[],
                &schema,
                || Ok(()),
            )
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        assert_eq!(mem.fresh.inner.read().docs.len(), MAX_L0_SLOTS - 1);

        // Adding 1 doc lands cleanly at slot 8,388,607 (total 8,388,608 slots).
        mem.insert_batch(
            vec![DocInput { id: 10, title: "boundaryword".into(), ..DocInput::default() }],
            &[],
            &schema,
            || Ok(()),
        )
        .unwrap();
        let wal_len_at_full = std::fs::metadata(&path).unwrap().len();
        assert!(wal_len_at_full > 0);
        assert_eq!(mem.fresh.inner.read().docs.len(), MAX_L0_SLOTS);
        {
            let inner = mem.fresh.inner.read();
            let posting = inner.postings.get("boundaryword").unwrap()[0];
            assert_eq!(posting.local_idx(), 8_388_607);
        }

        // One more doc (slot 8,388,608) is rejected cleanly with WAL and memtable unchanged.
        let err2 = mem
            .insert_batch(
                vec![DocInput { id: 11, title: "overflowword".into(), ..DocInput::default() }],
                &[],
                &schema,
                || Ok(()),
            )
            .unwrap_err();
        assert_eq!(err2.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), wal_len_at_full);
        assert_eq!(mem.fresh.inner.read().docs.len(), MAX_L0_SLOTS);
        assert!(!mem.fresh.inner.read().postings.contains_key("overflowword"));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn table_filter_id_resolution_respects_dual_table_mvcc_and_snapshots() {
        let schema = IndexSchema::default();
        let make = |id: u64, title: &str, tenant_id: u32| DocInput {
            id,
            tenant_id,
            title: title.into(),
            body: "common".into(),
            ..Default::default()
        };
        let mem = L0Memtable::empty([1.0; 4]);
        let initial: Vec<DocInput> =
            (1..=40u64).map(|id| make(id, "v1", ((id % 3) + 1) as u32)).collect();
        mem.insert_batch(initial, &[], &schema, || Ok(())).unwrap();
        let mem = mem.newest();

        // Split into `older` + `fresh`, then update some IDs and delete others in `fresh`.
        let mem = mem.split(0, [1.0; 4]);
        let updates = vec![
            make(5, "v2", 1),
            make(15, "v2", 2),
            make(25, "v2", 3),
            make(41, "fresh_only", 1),
            make(42, "fresh_only", 2),
        ];
        mem.insert_batch(updates, &[10, 20], &schema, || Ok(())).unwrap();
        let snap_before = mem.newest();

        // Land another write on the same `fresh` table AFTER `snap_before` was captured:
        // `snap_before` must still see the v2/v1 versions and NOT doc 43 or the delete of 5.
        mem.insert_batch(vec![make(43, "v3", 1)], &[5], &schema, || Ok(())).unwrap();
        let snap_after = mem.newest();

        let clock = Clock::new(Some(0), None);
        let all_ids: Vec<u64> = vec![43, 41, 5, 10, 15, 20, 25, 30, 5, 999]; // unsorted + dup + missing
        let mut filter = FilterSpec::default();
        filter.id_filter_mut().ids = Some(all_ids);
        filter.id_filter_mut().exclude_ids = Some(vec![25, 30]);

        let (hits_before, total_before) = snap_before.search_match_all(
            &clock,
            &filter,
            L0Exclude::Stems(&[]),
            SortBy::IdAsc,
            100,
            u64::MAX,
            None,
        );
        let ids_before: Vec<u64> = hits_before.iter().map(|h| h.id).collect();
        assert_eq!(ids_before, vec![5, 15, 41]);
        assert_eq!(total_before, 3);
        assert_eq!(snap_before.doc_at(hits_before[0].slot).unwrap().title, "v2");

        let (hits_after, total_after) = snap_after.search_match_all(
            &clock,
            &filter,
            L0Exclude::Stems(&[]),
            SortBy::IdAsc,
            100,
            u64::MAX,
            None,
        );
        let ids_after: Vec<u64> = hits_after.iter().map(|h| h.id).collect();
        assert_eq!(ids_after, vec![15, 41, 43]);
        assert_eq!(total_after, 3);

        // Term search with the same filter must match identical IDs in both snapshots.
        let stems = vec!["common".to_owned()];
        let (term_before, term_total_before) = snap_before.search_terms(
            &clock,
            &stems,
            None,
            false,
            FieldMask::All,
            &filter,
            L0Exclude::Stems(&[]),
            None,
            false,
            50,
            SortBy::IdAsc,
            100,
            u64::MAX,
            None,
            None,
        );
        assert_eq!(term_before.iter().map(|h| h.id).collect::<Vec<_>>(), vec![5, 15, 41]);
        assert_eq!(term_total_before, 3);
    }

    #[test]
    fn filtered_prefix_probe_resolves_l0_id_filter_at_most_once_per_part() {
        let schema = IndexSchema::default();
        let mem = L0Memtable::empty([1.0; 4]);
        // 120 distinct surfaces sharing prefix "pre", plus one unrelated doc (id = 999) so we
        // test both empty-resolved and non-empty-resolved ID filters.
        let mut docs: Vec<DocInput> = (1..=120u64)
            .map(|id| DocInput {
                id,
                title: format!("preword{id}"),
                body: format!("prebody{id}"),
                ..Default::default()
            })
            .collect();
        docs.push(DocInput {
            id: 999,
            title: "unrelated".into(),
            body: "other".into(),
            ..Default::default()
        });
        mem.insert_batch(docs, &[], &schema, || Ok(())).unwrap();
        let single_part = mem.newest();

        // Also build a two-part L0 (`older` + `fresh`) with distinct "pre*" surfaces in `fresh`.
        let split_mem = single_part.split(0, [1.0; 4]);
        let fresh_docs: Vec<DocInput> = (121..=200u64)
            .map(|id| DocInput {
                id,
                title: format!("preword{id}"),
                body: format!("prebody{id}"),
                ..Default::default()
            })
            .collect();
        split_mem.insert_batch(fresh_docs, &[], &schema, || Ok(())).unwrap();
        let two_parts = split_mem.newest();

        let clock = Clock::new(Some(0), None);
        let ticks = Ticks::new(&clock);
        let exact_stems = vec!["pre".to_owned(), "preword1".to_owned(), "preword2".to_owned()];

        // Filter 1: 500 IDs matching zero live docs in L0.
        let mut no_match_filter = FilterSpec::default();
        no_match_filter.id_filter_mut().ids = Some((10_000..10_500).collect());

        // Filter 2: 500 IDs including live doc 999 (which lacks any "pre*" surface), so the
        // resolved ID set is non-empty and every surface still probes `TableFilter::allows`.
        let mut non_empty_filter = FilterSpec::default();
        let mut ids: Vec<u64> = (10_000..10_499).collect();
        ids.push(999);
        non_empty_filter.id_filter_mut().ids = Some(ids);

        for (label, filter) in
            [("empty_ids", &no_match_filter), ("non_empty_ids", &non_empty_filter)]
        {
            ID_FILTER_RESOLVES.with(|c| c.set(0));
            assert!(!single_part.has_live_terms_or_prefix(
                &exact_stems,
                "pre",
                FieldMask::All,
                filter,
                &ticks,
            ));
            let single_resolves = ID_FILTER_RESOLVES.with(std::cell::Cell::get);
            assert!(
                single_resolves <= 1,
                "single-part {label}: expected <= 1 ID resolution across 120 surfaces, got {single_resolves}"
            );

            ID_FILTER_RESOLVES.with(|c| c.set(0));
            assert!(!two_parts.has_live_terms_or_prefix(
                &exact_stems,
                "pre",
                FieldMask::All,
                filter,
                &ticks,
            ));
            let two_resolves = ID_FILTER_RESOLVES.with(std::cell::Cell::get);
            assert!(
                two_resolves <= 2,
                "two-part {label}: expected <= 2 ID resolutions across 200 surfaces, got {two_resolves}"
            );
        }
    }

    #[test]
    fn absent_term_or_missing_required_word_runs_zero_l0_id_resolutions() {
        let dir = std::env::temp_dir().join(format!("talon_l0_lazy_ids_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = crate::TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let docs: Vec<DocInput> = (1..=50u64)
            .map(|id| DocInput {
                id,
                title: format!("alpha item {id}"),
                body: "beta common".into(),
                ..Default::default()
            })
            .collect();
        engine.upsert_batch_live(docs).unwrap();
        assert_eq!(engine.stats().unwrap().1.memory_documents, 50);

        let mut filter = FilterSpec::default();
        filter.id_filter_mut().ids = Some((1..=2_000u64).step_by(2).collect());

        let snap = engine.snap.load_full();
        let clock = Clock::new(Some(0), None);

        // 1. `search_terms`: single absent term.
        ID_FILTER_RESOLVES.with(|c| c.set(0));
        let (hits, total) = snap.l0.search_terms(
            &clock,
            &["absentword".to_owned()],
            None,
            false,
            FieldMask::All,
            &filter,
            L0Exclude::Stems(&[]),
            None,
            false,
            50,
            SortBy::Relevance,
            10,
            u64::MAX,
            None,
            None,
        );
        assert!(hits.is_empty() && total == 0);
        assert_eq!(ID_FILTER_RESOLVES.with(std::cell::Cell::get), 0);

        // 2. `search_terms`: `require_all = true` with one present and one absent term.
        ID_FILTER_RESOLVES.with(|c| c.set(0));
        let (hits, total) = snap.l0.search_terms(
            &clock,
            &["alpha".to_owned(), "absentword".to_owned()],
            None,
            true,
            FieldMask::All,
            &filter,
            L0Exclude::Stems(&[]),
            None,
            false,
            50,
            SortBy::Relevance,
            10,
            u64::MAX,
            None,
            None,
        );
        assert!(hits.is_empty() && total == 0);
        assert_eq!(ID_FILTER_RESOLVES.with(std::cell::Cell::get), 0);

        // 3. `search_synonym_and`: one group missing from L0.
        ID_FILTER_RESOLVES.with(|c| c.set(0));
        let (hits, total) = snap.l0.search_synonym_and(
            &clock,
            &[vec![0], vec![1]],
            &["alpha".to_owned(), "absentword".to_owned()],
            None,
            FieldMask::All,
            &filter,
            L0Exclude::Stems(&[]),
            None,
            50,
            SortBy::Relevance,
            10,
            u64::MAX,
            None,
            None,
        );
        assert!(hits.is_empty() && total == 0);
        assert_eq!(ID_FILTER_RESOLVES.with(std::cell::Cell::get), 0);

        // 4. `search_phrase`: phrase containing an absent word.
        ID_FILTER_RESOLVES.with(|c| c.set(0));
        let (hits, total) = snap.l0.search_phrase(
            &clock,
            &["alpha".to_owned(), "absentword".to_owned()],
            0,
            &[],
            FieldMask::All,
            None,
            None,
            &filter,
            L0Exclude::Stems(&[]),
            50,
            SortBy::Relevance,
            10,
            u64::MAX,
            None,
        );
        assert!(hits.is_empty() && total == 0);
        assert_eq!(ID_FILTER_RESOLVES.with(std::cell::Cell::get), 0);

        // 5. `QueryKind::Combined`: required sub-clause absent from L0 (`combined::search_memory`).
        let combined_req = crate::SearchRequest {
            query: crate::QueryKind::Combined {
                all: vec![
                    crate::QueryKind::Terms {
                        terms: vec!["alpha".into()],
                        require_all: true,
                        field_mask: FieldMask::All,
                        highlight: false,
                    },
                    crate::QueryKind::Terms {
                        terms: vec!["absentword".into()],
                        require_all: true,
                        field_mask: FieldMask::All,
                        highlight: false,
                    },
                ],
                any: Vec::new(),
                none: Vec::new(),
                prefer: Vec::new(),
                highlight: false,
            },
            filter: filter.clone(),
            limit: 10,
            ..Default::default()
        };
        ID_FILTER_RESOLVES.with(|c| c.set(0));
        let res = engine.search(&combined_req).unwrap();
        assert!(res.hits.is_empty() && res.total_hits == 0);
        assert_eq!(ID_FILTER_RESOLVES.with(std::cell::Cell::get), 0);

        // Sanity check: a matching query resolves the ID filter once and returns all 25 odd docs.
        ID_FILTER_RESOLVES.with(|c| c.set(0));
        let (_, total) = snap.l0.search_terms(
            &clock,
            &["alpha".to_owned()],
            None,
            false,
            FieldMask::All,
            &filter,
            L0Exclude::Stems(&[]),
            None,
            false,
            50,
            SortBy::IdAsc,
            50,
            u64::MAX,
            None,
            None,
        );
        assert_eq!(total, 25);
        assert_eq!(ID_FILTER_RESOLVES.with(std::cell::Cell::get), 1);

        drop((snap, engine));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

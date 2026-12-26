//! Reads all hits of a search page by page, from one state of the index and without starting again for
//! each page.

use super::cursor::InternalHit;
use super::filter::{resolve_filter_cached, top_k_by_ext_id};
use super::{documents, execute_search_multi_inner, rank, read_hits, Part, SearchedWords};
use crate::doc::{DocInput, FilterSpec, QueryKind, SearchHit, SearchRequest, SortBy};
use crate::memtable::{L0Memtable, L0Part, L0Parts};
use crate::schema::IndexSchema;
use crate::segment::{CachedFilter, MmapSegment, SegmentTombstones};
use crate::{EngineCore, EngineSnapshot};
use std::cmp::Reverse;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

/// Rows on the first page when the caller names no limit. Many read no more.
const FIRST_PAGE: usize = 256;
/// Most rows on a page with documents, and on every page after the first.
const PAGE: usize = 1_024;
/// Rows on the first page without documents.
const LARGE_PAGE: usize = 4_096;
/// Hits that are kept for later pages, 40 bytes each. A search with more is ranked again after them.
const MOST_KEPT: usize = if cfg!(test) { 3_000 } else { 1 << 20 };

/// The hits of a search after the pages that were read.
pub struct HitPages {
    snap: Arc<EngineSnapshot>,
    memory: Memory,
    req: SearchRequest,
    /// Hits on the pages before, with those that `offset` skipped.
    passed: usize,
    /// How many more the caller wants, if not all.
    left: Option<usize>,
    /// Rows on the next page. Each has twice as many, because a caller can stop at any row.
    size: usize,
    rest: Rest,
}

/// Where the next hits come from.
enum Rest {
    /// All documents in the order of their IDs, after this one. `ById` when they are needed.
    After(u64),
    ById(ById),
    /// Hits that are ranked already. When they are used up, there are more unless these were the last.
    Ranked {
        hits: std::vec::IntoIter<InternalHit>,
        words: SearchedWords,
        last: bool,
    },
}

impl fmt::Debug for HitPages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HitPages").field("passed", &self.passed).finish_non_exhaustive()
    }
}

impl HitPages {
    pub(crate) fn first(
        engine: &EngineCore,
        mut req: SearchRequest,
        limit: Option<usize>,
    ) -> (Vec<SearchHit>, Option<Self>) {
        let schema = engine.schema();
        let largest = if req.include_docs && req.only_doc.is_none() { PAGE } else { LARGE_PAGE };
        req.limit = limit.map_or(FIRST_PAGE, |l| l.clamp(1, largest));
        let one_page = limit.is_some_and(|l| l <= largest);
        let search = |snap: &EngineSnapshot, l0: &L0Memtable| {
            let part = Part::new(None, &snap.segments, &snap.tombstones, l0);
            if req.offset > 0 && req.offset >= documents(part.segments, l0) {
                return Vec::new();
            }
            execute_search_multi_inner(part, schema, &req, false, true).hits
        };
        if limit == Some(0) {
            return (Vec::new(), None);
        }
        // More pages need the documents in memory as they are for the first one. Which these are takes a
        // while to note, so that waits until there are more, unless something is written meanwhile.
        let (mut snap, before) = if one_page {
            (engine.snap.load_full(), (0, 0))
        } else {
            engine.between_writes(|s| counts(&s.l0.read()))
        };
        let mut hits = search(&snap, &snap.l0);
        let mut memory = None;
        let is_there = |hits: &[SearchHit]| hits.iter().any(|h| req.only_doc == Some(h.id));
        if !one_page && hits.len() == req.limit && !is_there(&hits) {
            let mut noted = Memory::of(&snap.l0);
            if noted.counts != before {
                (snap, noted) = engine.between_writes(|s| Memory::of(&s.l0));
                hits = noted.search(schema, |l0| search(&snap, l0));
            }
            memory = Some(noted);
        }
        let read = hits.len();
        let left = limit.map(|l| l.saturating_sub(read));
        let after = hits.last().map(|h| h.id);
        if let Some(id) = req.only_doc {
            hits.retain(|h| h.id == id);
            if !hits.is_empty() {
                return (hits, None);
            }
        }
        let (Some(after), Some(memory)) = (after.filter(|_| read == req.limit), memory) else {
            return (hits, None);
        };
        let by_id = matches!(req.query, QueryKind::MatchAll)
            && req.exclude_terms.is_empty()
            && !matches!(req.sort_by, SortBy::YearAsc | SortBy::YearDesc);
        let rest = if by_id {
            Rest::After(after)
        } else {
            Rest::Ranked { hits: Vec::new().into_iter(), words: SearchedWords::none(), last: false }
        };
        let passed = req.offset.saturating_add(read);
        let size = (read * 2).min(PAGE);
        let pages = Self { snap, memory, req, passed, left, size, rest };
        if hits.is_empty() {
            return pages.next(schema);
        }
        (hits, Some(pages))
    }

    pub(crate) fn next(mut self, schema: &IndexSchema) -> (Vec<SearchHit>, Option<Self>) {
        loop {
            let want = self.left.unwrap_or(self.size).min(self.size);
            self.size = (self.size * 2).min(PAGE);
            let mut page = self.take(want, schema);
            self.passed += page.len();
            if let Some(left) = &mut self.left {
                *left -= page.len();
            }
            let ended = page.len() < want && !matches!(self.rest, Rest::Ranked { last: false, .. });
            if let Some(id) = self.req.only_doc {
                page.retain(|h| h.ext_id == id);
                if page.is_empty() && !ended {
                    continue;
                }
            }
            let none = SearchedWords::none();
            let words = if let Rest::Ranked { words, .. } = &self.rest { words } else { &none };
            let EngineSnapshot { segments, tombstones, .. } = &*self.snap;
            let part = Part::new(None, segments, tombstones, &self.memory.l0);
            let hits = read_hits(part, schema, &self.req, false, &page, words);
            let ended = ended || self.left == Some(0) || self.req.only_doc.is_some();
            return (hits, (!ended).then_some(self));
        }
    }

    /// The next `want` hits. Fewer only at the end, or before `Rest::Ranked` ranks more.
    fn take(&mut self, want: usize, schema: &IndexSchema) -> Vec<InternalHit> {
        if let Rest::After(id) = self.rest {
            self.rest = Rest::ById(ById::after(id, &self.snap, &self.memory, &self.req));
        }
        let (hits, words, last) = match &mut self.rest {
            Rest::Ranked { hits, words, last } => (hits, words, last),
            Rest::ById(hits) => return hits.take(want).collect(),
            Rest::After(_) => return Vec::new(),
        };
        if hits.len() == 0 && !*last {
            // Without a limit twice as many as all before, so that a search which goes on ranks seldom,
            // and one that stops soon ranks few hits for nothing.
            let more = self.left.unwrap_or(self.passed.saturating_mul(2)).min(MOST_KEPT);
            let (segments, dead) = (&self.snap.segments, &self.snap.tombstones);
            let (req, passed) = (&self.req, self.passed);
            let mut ranked = self.memory.search(schema, |l0| {
                let part = Part::new(None, segments, dead, l0);
                rank(part, schema, req, None, passed, more, None)
            });
            ranked.hits.shrink_to_fit();
            *last = ranked.hits.len() < more;
            *hits = ranked.hits.into_iter();
            *words = ranked.words;
        }
        hits.take(want).collect()
    }
}

/// How many slots and documents there are. Every write changes one of them: a new document takes a slot,
/// and a deletion without one leaves fewer documents.
fn counts(parts: &L0Parts<'_>) -> (usize, usize) {
    parts.iter().fold((0, 0), |(slots, docs), p| (slots + p.docs.len(), docs + p.len()))
}

/// The documents in memory when the first page was read. Later writes go to the same table.
struct Memory {
    l0: Arc<L0Memtable>,
    counts: (usize, usize),
    /// Which slots had a document that can be found. `None` for a table of our own, where all have.
    found: Option<Vec<bool>>,
}

impl Memory {
    fn of(l0: &Arc<L0Memtable>) -> Self {
        let parts = l0.read();
        let counts = counts(&parts);
        let (slots, documents) = counts;
        if documents == 0 {
            return Self { l0: Arc::new(L0Memtable::empty([1.0; 3])), counts, found: None };
        }
        let mut found = vec![true; slots];
        if documents != slots {
            let any = FilterSpec::default();
            for part in parts.iter() {
                let of_part = found.iter_mut().skip(part.base as usize);
                of_part.zip(0..part.docs.len() as u32).for_each(|(f, p)| *f = part.allows(p, &any));
            }
        }
        Self { l0: Arc::clone(l0), counts, found: Some(found) }
    }

    /// Calls `each` with every document of that time and its slot, one list for each table.
    fn tables<T>(&self, each: impl Fn(u32, &DocInput) -> Option<T>) -> Vec<Vec<T>> {
        let was_found =
            |slot| self.found.as_ref().is_none_or(|found| found.get(slot) == Some(&true));
        let of_table = |part: &L0Part<'_>| {
            let slots = (part.base..).zip(&part.docs);
            let then = slots.filter(|&(slot, _)| was_found(slot as usize));
            then.filter_map(|(slot, d)| each(slot, &d.doc)).collect()
        };
        self.l0.read().iter().map(of_table).collect()
    }

    fn is_written(&self) -> bool {
        self.found.is_some() && counts(&self.l0.read()) != self.counts
    }

    /// Runs a search, which counts words, on the documents of that time. After a write, also one that
    /// came during the search, that needs a table without it.
    fn search<T>(&mut self, schema: &IndexSchema, search: impl Fn(&L0Memtable) -> T) -> T {
        if !self.is_written() {
            let found = search(&self.l0);
            if !self.is_written() {
                return found;
            }
        }
        self.copy(schema);
        search(&self.l0)
    }

    fn copy(&mut self, schema: &IndexSchema) {
        let l0 = &self.l0;
        let mut tables = self.tables(|_, doc| Some(doc.clone())).into_iter();
        // Each table weighs its words by averages of its own.
        let mut copy = L0Memtable::empty(l0.wal_avgdl());
        let first = tables.next().unwrap_or_default();
        let mut done = copy.insert_batch(first, schema);
        if let Some(second) = tables.next() {
            copy = copy.split(0, l0.avgdl());
            done = done.and_then(|_| copy.insert_batch(second, schema));
        }
        // It fails only when a log does, and the copy has none.
        debug_assert!(done.is_ok());
        self.l0 = Arc::new(copy);
        self.found = None;
    }
}

/// All documents that a filter allows, in the order of their IDs.
struct ById {
    descending: bool,
    /// The segments, oldest first, then memory, each with its next document.
    sources: Vec<(usize, IdAndDoc, Source)>,
    last: u64,
}

type IdAndDoc = (u64, u32);

enum Source {
    Segment(Walk),
    /// Few documents of a segment, or those in memory.
    List(std::vec::IntoIter<IdAndDoc>),
}

impl Iterator for Source {
    type Item = IdAndDoc;

    fn next(&mut self) -> Option<IdAndDoc> {
        match self {
            Self::Segment(walk) => walk.next(),
            Self::List(list) => list.next(),
        }
    }
}

impl ById {
    fn after(last: u64, snap: &EngineSnapshot, memory: &Memory, req: &SearchRequest) -> Self {
        let descending = req.sort_by == SortBy::IdDesc;
        let is_after = |id: u64| if descending { id < last } else { id > last };
        let mut sources = Vec::with_capacity(snap.segments.len() + 1);
        let mut add = |seg_idx: usize, mut source: Source| {
            if let Some(first) = source.next() {
                sources.push((seg_idx, first, source));
            }
        };
        for (i, (seg, dead)) in snap.segments.iter().zip(&snap.tombstones).enumerate() {
            let filter = resolve_filter_cached(seg, &req.filter);
            let few = seg.meta.doc_count / 8;
            let live = |d: &u32| !dead.contains(*d) && is_after(seg.external_id(*d));
            let sorted = |docs: &mut dyn Iterator<Item = u32>, most: usize| {
                Source::List(top_k_by_ext_id(seg, docs, most, !descending).into_iter())
            };
            match filter {
                Some(CachedFilter::Empty) => {}
                Some(CachedFilter::Range(lo, hi)) if hi - lo < few => {
                    add(i, sorted(&mut (lo..=hi).filter(live), (hi - lo) as usize + 1));
                }
                Some(CachedFilter::Bitmap(docs)) if docs.len() < u64::from(few) => {
                    add(i, sorted(&mut docs.iter().filter(live), docs.len() as usize));
                }
                filter => add(i, Source::Segment(Walk::after(last, seg, dead, filter, descending))),
            }
        }
        let allowed = |slot: u32, doc: &DocInput| {
            (is_after(doc.id) && req.filter.matches_doc(doc)).then_some((doc.id, slot))
        };
        let mut in_memory = memory.tables(allowed).concat();
        in_memory.sort_unstable();
        if descending {
            in_memory.reverse();
        }
        add(usize::MAX, Source::List(in_memory.into_iter()));
        Self { descending, sources, last }
    }
}

impl Iterator for ById {
    type Item = InternalHit;

    fn next(&mut self) -> Option<InternalHit> {
        loop {
            let ids = self.sources.iter().map(|(_, (id, _), _)| *id).enumerate();
            let (at, _) = if self.descending {
                ids.min_by_key(|&(_, id)| Reverse(id))?
            } else {
                ids.min_by_key(|&(_, id)| id)?
            };
            let (seg_idx, next, source) = &mut self.sources[at];
            let (seg_idx, (ext_id, internal_doc)) = (*seg_idx, *next);
            match source.next() {
                Some(after) => *next = after,
                None => drop(self.sources.remove(at)),
            }
            // A document that is on its way from one source to another is in both.
            if ext_id != self.last {
                self.last = ext_id;
                let (score, body_pos, sort_year) = (1.0, None, 0);
                return Some(InternalHit {
                    ext_id,
                    score,
                    seg_idx,
                    internal_doc,
                    body_pos,
                    sort_year,
                });
            }
        }
    }
}

/// Goes through the documents of a segment in the order of their IDs.
struct Walk {
    seg: Arc<MmapSegment>,
    dead: SegmentTombstones,
    none_dead: bool,
    filter: Option<CachedFilter>,
    descending: bool,
    ranks: Range<usize>,
}

impl Walk {
    fn doc_at(seg: &MmapSegment, rank: usize) -> u32 {
        if seg.docids_monotonic() {
            rank as u32
        } else {
            seg.doc_at_id_rank(rank)
        }
    }

    fn after(
        last: u64,
        seg: &Arc<MmapSegment>,
        dead: &SegmentTombstones,
        filter: Option<CachedFilter>,
        descending: bool,
    ) -> Self {
        let (mut from, mut to) = (0, seg.meta.doc_count as usize);
        let end = to;
        while from < to {
            let middle = from.midpoint(to);
            let id = seg.external_id(Self::doc_at(seg, middle));
            if id < last || id == last && !descending {
                from = middle + 1;
            } else {
                to = middle;
            }
        }
        let ranks = if descending { 0..from } else { from..end };
        let none_dead = dead.is_empty();
        Self { seg: Arc::clone(seg), dead: dead.clone(), none_dead, filter, descending, ranks }
    }

    fn allows(&self, doc: u32) -> bool {
        (self.none_dead || !self.dead.contains(doc))
            && match &self.filter {
                None => true,
                Some(CachedFilter::Empty) => false,
                Some(CachedFilter::Range(lo, hi)) => (*lo..=*hi).contains(&doc),
                Some(CachedFilter::Bitmap(docs)) => docs.contains(doc),
                Some(CachedFilter::Exclude(docs)) => !docs.contains(doc),
            }
    }
}

impl Iterator for Walk {
    type Item = IdAndDoc;

    fn next(&mut self) -> Option<IdAndDoc> {
        loop {
            let rank = if self.descending { self.ranks.next_back() } else { self.ranks.next() }?;
            let doc = Self::doc_at(&self.seg, rank);
            if self.allows(doc) {
                return Some((self.seg.external_id(doc), doc));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_query;
    use crate::TalonEngine;

    const WORDS: [&str; 6] = ["leave", "policy", "nurse", "overtime", "handbook", "remote"];

    fn doc(id: u64, version: u64) -> DocInput {
        let n = id.wrapping_mul(0x9E37_79B9).wrapping_add(version * 7);
        let word = |k: u64| WORDS[(n / k % 6) as usize];
        DocInput {
            id,
            title: format!("{} {} {version}", word(1), word(7)),
            body: format!("{} {} {} and more", word(11), word(61), word(13))
                .repeat(id as usize % 3 + 1),
            tenant_id: (n % 5) as u32,
            status: ["active", "draft"][(n / 5 % 2) as usize].to_owned(),
            year: 2020 + (n / 3 % 6) as u32,
            ..DocInput::default()
        }
    }

    /// Several segments, one with its IDs out of order, deleted and replaced documents, and documents in
    /// memory.
    fn engine(name: &str) -> (std::path::PathBuf, TalonEngine) {
        let dir = std::env::temp_dir().join(format!("talon_pages_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let eng = TalonEngine::open_or_create(&dir, IndexSchema::default()).unwrap();
        for part in 0..3 {
            eng.upsert_batch_live((0..2_000).map(|i| doc(i * 3 + part, 0)).collect()).unwrap();
            eng.flush_l0(1).unwrap();
        }
        eng.upsert_batch_live((0..900).map(|i| doc(i * 11, 1)).collect()).unwrap();
        eng.delete_batch_live(&(0..300).map(|i| i * 17 + 1).collect::<Vec<_>>()).unwrap();
        (dir, eng)
    }

    fn requests() -> Vec<SearchRequest> {
        let filters = [
            FilterSpec::default(),
            FilterSpec { tenant_id: Some(3), ..FilterSpec::default() },
            FilterSpec {
                exclude_statuses: Some(vec!["draft".to_owned()]),
                year_min: Some(2022),
                ..FilterSpec::default()
            },
            FilterSpec {
                exclude_statuses: Some(vec!["draft".to_owned()]),
                ..FilterSpec::default()
            },
        ];
        let sorts =
            [SortBy::Relevance, SortBy::IdAsc, SortBy::IdDesc, SortBy::YearDesc, SortBy::YearAsc];
        let mut all = Vec::new();
        for q in ["*", "* -nurse", "policy", "leave | nurse", "poli*", "*andb*", "\"nurse policy\""]
        {
            for filter in &filters {
                for sort_by in sorts {
                    let filter = filter.clone();
                    all.push(SearchRequest { filter, sort_by, ..parse_query(q, 20) });
                }
            }
        }
        all
    }

    type Row = (u64, u32, Option<String>);

    fn rows(hits: Vec<SearchHit>) -> impl Iterator<Item = Row> {
        hits.into_iter().map(|h| (h.id, h.score.to_bits(), h.doc.map(|d| d.title)))
    }

    fn all_pages(
        eng: &TalonEngine,
        req: &SearchRequest,
        limit: Option<usize>,
        mut between: impl FnMut(),
    ) -> Vec<Row> {
        let (hits, mut more) = eng.first_hits(req.clone(), limit);
        let mut found: Vec<Row> = rows(hits).collect();
        while let Some(pages) = more {
            between();
            let (hits, after) = eng.next_hits(pages);
            found.extend(rows(hits));
            more = after;
        }
        found
    }

    #[test]
    fn pages_together_are_the_whole_search() {
        let (dir, eng) = engine("whole");
        let mut largest = 0;
        for (n, mut req) in requests().into_iter().enumerate() {
            req.include_docs = n % 2 == 0;
            req.limit = 10_000;
            let whole: Vec<Row> = rows(eng.search_unclamped(&req).hits).collect();
            largest = largest.max(whole.len());
            assert_eq!(all_pages(&eng, &req, None, || ()), whole, "{req:?}");
            for (offset, limit) in [(0, 1_500), (700, 1_100), (5_000, 5_000), (9_999, 3)] {
                req.offset = offset;
                let want: Vec<Row> = whole.iter().skip(offset).take(limit).cloned().collect();
                assert_eq!(all_pages(&eng, &req, Some(limit), || ()), want, "{offset} {req:?}");
            }
            req.offset = 0;
            for id in [whole.last().map_or(0, |r| r.0), 1] {
                req.only_doc = Some(id);
                let want: Vec<u64> = whole.iter().map(|r| r.0).filter(|&i| i == id).collect();
                let got: Vec<u64> =
                    all_pages(&eng, &req, None, || ()).into_iter().map(|r| r.0).collect();
                assert_eq!(got, want, "{req:?}");
            }
        }
        assert!(largest > 4 * PAGE);
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_limit_of_zero_finds_nothing() {
        let (dir, eng) = engine("zero");
        for req in [parse_query("*", 20), parse_query("policy", 20)] {
            assert_eq!(all_pages(&eng, &req, Some(0), || ()), []);
            let one = SearchRequest { only_doc: Some(5), ..req };
            assert_eq!(all_pages(&eng, &one, Some(0), || ()), []);
        }
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_limit_or_offset_past_every_document_takes_no_room() {
        let (dir, eng) = engine("far");
        for mut req in requests().into_iter().step_by(2) {
            req.limit = 10_000;
            let whole: Vec<Row> = rows(eng.search_unclamped(&req).hits).collect();
            for far in [6_900, 4_000_000_000_000, usize::MAX] {
                req.offset = far;
                for limit in [Some(10), None] {
                    assert_eq!(all_pages(&eng, &req, limit, || ()), [], "{far} {req:?}");
                }
                assert!(eng.search_unclamped(&req).hits.is_empty(), "{far} {req:?}");
                req.offset = 0;
                let limited = SearchRequest { limit: far, ..req.clone() };
                let found: Vec<Row> = rows(eng.search_unclamped(&limited).hits).collect();
                assert_eq!(found, whole, "{far} {req:?}");
                assert_eq!(all_pages(&eng, &req, Some(far), || ()), whole, "{far} {req:?}");
            }
        }
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Replaced, deleted and new documents, a flush and a merge after each page.
    #[test]
    fn writes_between_pages_change_none_of_them() {
        let (dir, eng) = engine("writes");
        let mut version = 1;
        for mut req in requests().into_iter().step_by(3) {
            req.include_docs = true;
            req.limit = 10_000;
            let before: Vec<Row> = rows(eng.search_unclamped(&req).hits).collect();
            let mut step = 0;
            let got = all_pages(&eng, &req, None, || {
                version += 1;
                step += 1;
                let new = (0..40).map(|i| doc((i * 151 + version * 13) % 7_000, version));
                eng.upsert_batch_live(new.collect()).unwrap();
                eng.delete_batch_live(&[version % 6_000, version * 7 % 6_000]).unwrap();
                if version % 20 == 0 && step == 1 {
                    eng.flush_l0(1).unwrap();
                }
                if version % 80 == 0 {
                    eng.compact(1).unwrap();
                }
            });
            assert!(got == before, "{} {} {req:?}", got.len(), before.len());
        }
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// While a flush is under way there are two tables, each with averages of its own.
    #[test]
    fn a_copy_of_memory_has_both_tables() {
        let schema = IndexSchema::default();
        let docs = |ids: Range<u64>, version| ids.map(|i| doc(i, version)).collect::<Vec<_>>();
        let first = L0Memtable::empty([3.0, 1.0, 20.0]);
        first.insert_batch(docs(0..60, 0), &schema).unwrap();
        let l0 = Arc::new(first.split(0, [2.0, 1.0, 9.0]));
        l0.insert_batch(docs(50..90, 1), &schema).unwrap();
        l0.delete_batch(&[3, 55]).unwrap();
        let seen = |l0: &L0Memtable| {
            let mut docs: Vec<_> = l0.live_docs().iter().map(|d| (d.id, d.title.clone())).collect();
            docs.sort();
            let stems = ["leav", "nurs", "overtim"].map(str::to_owned);
            let (hits, total) = l0.search_terms(
                &stems,
                None,
                false,
                crate::doc::FieldMask::All,
                &FilterSpec::default(),
                crate::memtable::L0Exclude::Stems(&[]),
                None,
                true,
                100,
                SortBy::Relevance,
                usize::MAX,
                None,
            );
            let hits: Vec<_> = hits.iter().map(|h| (h.id, h.score.to_bits())).collect();
            (docs, hits, total, l0.len(), stems.map(|s| l0.term_df(&s)))
        };
        let before = seen(&l0);
        assert!(before.2 > 20 && before.3 == 88);
        let mut memory = Memory::of(&l0);
        assert_eq!(memory.search(&schema, seen), before);
        assert!(Arc::ptr_eq(&memory.l0, &l0), "nothing was written");
        l0.insert_batch(docs(10..20, 2), &schema).unwrap();
        l0.insert_batch(docs(200..230, 2), &schema).unwrap();
        l0.delete_batch(&[30, 70]).unwrap();
        assert_ne!(seen(&l0), before);
        assert_eq!(memory.search(&schema, seen), before);
    }

    /// Another thread replaces all documents of a customer, or deletes some of them, over and over.
    #[test]
    fn all_pages_are_of_one_state_while_another_thread_writes() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (dir, eng) = engine("thread");
        let all = |version| -> Vec<DocInput> {
            (0..900).map(|i| DocInput { tenant_id: 50, ..doc(i * 7, version) }).collect()
        };
        let policies = |version: u64| {
            let has = |d: &DocInput| d.title.contains("policy") || d.body.contains("policy");
            all(version).iter().filter(|d| has(d)).map(|d| d.id).collect::<Vec<_>>()
        };
        let gone: Vec<u64> = (0..900).step_by(9).map(|i| i * 7).collect();
        eng.upsert_batch_live(all(100)).unwrap();
        let filter = FilterSpec { tenant_id: Some(50), ..FilterSpec::default() };
        let done = AtomicBool::new(false);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                for version in (101..).take_while(|_| !done.load(Ordering::Relaxed)) {
                    eng.upsert_batch_live(all(version)).unwrap();
                    eng.delete_batch_live(&gone).unwrap();
                }
            });
            let check = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                for n in 0..240 {
                    let (q, sort_by) = [
                        ("*", SortBy::IdAsc),
                        ("policy", SortBy::Relevance),
                        ("*", SortBy::IdDesc),
                        ("policy", SortBy::YearDesc),
                    ][n % 4];
                    let mut req = parse_query(q, 20);
                    (req.filter, req.sort_by, req.include_docs) = (filter.clone(), sort_by, true);
                    let found = all_pages(&eng, &req, None, std::thread::yield_now);
                    let version =
                        |r: &Row| r.2.as_ref().unwrap().rsplit(' ').next().unwrap().to_owned();
                    let first = version(&found[0]);
                    assert!(found.iter().all(|r| version(r) == first), "{n}: two versions");
                    let mut ids: Vec<u64> = found.iter().map(|r| r.0).collect();
                    ids.sort_unstable();
                    let every = if q == "*" {
                        (0..900).map(|i| i * 7).collect()
                    } else {
                        policies(first.parse().unwrap())
                    };
                    let left: Vec<u64> =
                        every.iter().copied().filter(|i| !gone.contains(i)).collect();
                    assert!(ids == every || ids == left, "{n}: {} of {}", ids.len(), every.len());
                }
            }));
            done.store(true, Ordering::Relaxed);
            check.unwrap();
        });
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_last_page_or_a_drop_frees_what_was_kept() {
        let (dir, eng) = engine("frees");
        for q in ["*", "policy"] {
            for read_all in [true, false] {
                let kept = Arc::downgrade(&eng.snap.load_full());
                let table = Arc::downgrade(eng.snap.load().l0.fresh());
                let (_, more) = eng.first_hits(parse_query(q, 20), None);
                eng.upsert_live(doc(1, 9)).unwrap();
                assert!(kept.upgrade().is_some());
                if read_all {
                    let mut more = more;
                    while let Some(pages) = more {
                        more = eng.next_hits(pages).1;
                    }
                } else {
                    drop(more);
                }
                eng.flush_l0(1).unwrap();
                assert!(kept.upgrade().is_none(), "{q}");
                assert!(table.upgrade().is_none(), "{q}");
            }
        }
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! Reads all hits of a search page by page, from one state of the index and without starting again for
//! each page.

use super::cursor::InternalHit;
use super::filter::{resolve_filter_with_flags, top_k_by_ext_id, FilterFlags};
use super::near::{self, Found};
use super::plan::has_score;
use super::sorted::{read_scores, scored, unsorted};
use super::typed;
use super::{
    documents, execute_search_multi_inner, rank, rank_only, read_hits, sort_one, Part,
    SearchedWords,
};
use crate::clock::{Clock, Ticks};
use crate::combined::prepare_request;
use crate::doc::{DocInput, FilterSpec, QueryKind, SearchHit, SearchRequest, SortBy};
use crate::memtable::TableFilter;
use crate::own::{After, FieldKind, SortBy as By};
use crate::schema::IndexSchema;
use crate::segment::{CachedFilter, MmapSegment, SegmentTombstones};
use crate::{EngineCore, EngineSnapshot};
use std::cmp::Reverse;
use std::fmt;
use std::io;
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
    /// Primary snapshot for hydrating `hit.doc` when `req.include_private` runs on the companion view.
    hydrate: Option<Arc<EngineSnapshot>>,
    /// Companion full-view schema when searching `private` fields, otherwise `None` (use caller's schema).
    priv_schema: Option<IndexSchema>,
    req: SearchRequest,
    /// The words near those of the search, which every page takes too.
    near: Found,
    /// Hits on the pages before, with those that `offset` skipped.
    passed: usize,
    /// How many more the caller wants, if not all.
    left: Option<usize>,
    /// Rows on the next page. Each has twice as many, because a caller can stop at any row.
    size: usize,
    rest: Rest,
}

/// A failed companion capture affects only requests that need the private view.
#[derive(Clone)]
pub(crate) enum PrivateError {
    Damaged(crate::checked::Damaged),
    HalfPublished,
    /// No private and primary view of one finished write.
    Unpaired(io::ErrorKind, String),
}

impl PrivateError {
    pub(crate) fn error(&self) -> io::Error {
        match self {
            Self::Damaged(why) => why.clone().into(),
            Self::HalfPublished => io::Error::other(
                "private index is out of sync after a failed write; reopen the index to rebuild it",
            ),
            Self::Unpaired(kind, why) => io::Error::new(*kind, why.clone()),
        }
    }
}

/// One state of an index, for searches that belong together. As [`HitPages`], it keeps this state in memory and
/// on disk.
#[derive(Clone)]
pub struct IndexState {
    pub(crate) primary: Arc<EngineSnapshot>,
    pub(crate) private: Result<Option<(Arc<EngineSnapshot>, IndexSchema)>, PrivateError>,
    /// Why `primary` cannot give the documents of hits in `private`. The two can be of different writes then.
    pub(crate) unpaired: Option<PrivateError>,
}

impl fmt::Debug for IndexState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IndexState").finish_non_exhaustive()
    }
}

impl IndexState {
    /// What `req` searches instead of the primary, if anything.
    pub(crate) fn private_for(
        &self,
        req: &SearchRequest,
    ) -> io::Result<Option<&(Arc<EngineSnapshot>, IndexSchema)>> {
        if !req.include_private {
            return Ok(None);
        }
        let private = self.private.as_ref().map_err(PrivateError::error)?;
        match &self.unpaired {
            Some(why) if req.include_docs => Err(why.error()),
            _ => Ok(private.as_ref()),
        }
    }

    /// A document as it was then.
    pub fn get_doc(&self, id: u64) -> io::Result<Option<DocInput>> {
        crate::whole(|| EngineCore::get_doc_in_snap(&self.primary, id))
    }

    /// Whether a document has more than one value in a field in `filters`, without a look at them. It can be one
    /// that was deleted, until it is merged away.
    pub fn has_several(&self, name: &str, kind: FieldKind) -> bool {
        let in_segment = |seg: &Arc<MmapSegment>| {
            seg.meta.doc_count > 0 && seg.own().is_none_or(|own| own.has_several((name, kind)))
        };
        self.primary.segments.iter().any(in_segment) || self.primary.l0.has_several((name, kind))
    }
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

impl Rest {
    fn none_yet() -> Self {
        Self::Ranked { hits: Vec::new().into_iter(), words: SearchedWords::none(), last: false }
    }
}

impl fmt::Debug for HitPages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HitPages").field("passed", &self.passed).finish_non_exhaustive()
    }
}

pub(super) fn all_of<'a>(snap: &'a EngineSnapshot, clock: &'a Clock) -> Part<'a> {
    Part::new(None, snap.segments(), snap.tombstones(), &snap.l0, clock)
}

/// The search that finds what `req` does, and the words near those of it.
fn with_near(
    snap: &EngineSnapshot,
    schema: &IndexSchema,
    req: SearchRequest,
    clock: &Clock,
) -> io::Result<(SearchRequest, Found, Option<IndexSchema>)> {
    typed::check(schema, &req)?;
    let part = [all_of(snap, clock)];
    let req = if req.allow_typos {
        super::demote_dead_prefer_exact_prefixes(&part, schema, &req).unwrap_or(req)
    } else {
        req
    };
    let (req, schema_without_synonyms) =
        match prepare_request(&req, schema, typed::is_on(schema, &req))? {
            Some(p) => (p.req, p.schema_without_synonyms),
            None => (req, None),
        };
    if !req.allow_typos {
        return Ok((req, Found::default(), schema_without_synonyms));
    }
    let mut near = near::find(&part, schema, &req)?;
    Ok((near.apart.take().unwrap_or(req), near, schema_without_synonyms))
}

impl HitPages {
    pub(crate) fn first(
        state: IndexState,
        schema: &IndexSchema,
        req: SearchRequest,
        limit: Option<usize>,
    ) -> io::Result<(Vec<SearchHit>, Option<Self>)> {
        if req.group_by.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "group_by is not supported with paged hit iterators; use search",
            ));
        }
        schema.check_customer_filter(&req.filter)?;
        let (snap, hydrate, mut priv_schema) = match state.private_for(&req)?.cloned() {
            Some((ps, pschema)) => (ps, Some(state.primary), Some(pschema)),
            None => (state.primary, None, None),
        };
        if limit == Some(0) {
            return Ok((Vec::new(), None));
        }
        let clock = req.clock();
        all_of(&snap, &clock).check_filter(&req)?;
        let (mut req, near, schema_without_synonyms) = {
            let eff = priv_schema.as_ref().unwrap_or(schema);
            with_near(&snap, eff, req, &clock)?
        };
        if let Some(no_syn) = schema_without_synonyms {
            priv_schema = Some(no_syn);
        }
        let eff_schema = priv_schema.as_ref().unwrap_or(schema);
        let largest = if req.include_docs && req.only_doc.is_none() { PAGE } else { LARGE_PAGE };
        req.limit = limit.map_or(FIRST_PAGE, |l| l.clamp(1, largest));
        let by_relevance = req.sort.is_empty() && req.sort_by == SortBy::Relevance;
        if req.need_scores && !by_relevance && has_score(&req.query) {
            let rest = Rest::none_yet();
            let (passed, size) = (req.offset, req.limit);
            return Self { snap, hydrate, priv_schema, req, near, passed, left: limit, size, rest }
                .next(schema);
        }
        let mut hits = if req.offset > 0 && req.offset >= documents(&snap.segments, &snap.l0) {
            Vec::new()
        } else if let Some(ref primary) = hydrate {
            let allow_first = clock.used_bytes() == 0;
            let inner = if req.include_docs {
                SearchRequest { include_docs: false, ..req.clone() }
            } else {
                req.clone()
            };
            let mut found = execute_search_multi_inner(
                all_of(&snap, &clock).with_near(&near),
                eff_schema,
                &inner,
                false,
                true,
            )?
            .hits;
            if req.include_docs {
                EngineCore::hydrate_private_hits_in(
                    primary,
                    &mut found,
                    &req,
                    &clock,
                    allow_first,
                )?;
            }
            found
        } else {
            execute_search_multi_inner(
                all_of(&snap, &clock).with_near(&near),
                eff_schema,
                &req,
                false,
                true,
            )?
            .hits
        };
        let read = hits.len();
        let left = limit.map(|l| l.saturating_sub(read));
        let after = hits.last().map(|h| h.id);
        if let Some(id) = req.only_doc {
            hits.retain(|h| h.id == id);
            if !hits.is_empty() {
                return Ok((hits, None));
            }
        }
        let Some(after) = after.filter(|_| read == req.limit && left != Some(0)) else {
            return Ok((hits, None));
        };
        let by_id = matches!(req.query, QueryKind::MatchAll)
            && req.exclude_terms.is_empty()
            && req.sort.is_empty()
            && !matches!(req.sort_by, SortBy::YearAsc | SortBy::YearDesc);
        let rest = if by_id { Rest::After(after) } else { Rest::none_yet() };
        let passed = req.offset.saturating_add(read);
        let size = (read * 2).min(PAGE);
        let pages = Self { snap, hydrate, priv_schema, req, near, passed, left, size, rest };
        if hits.is_empty() {
            return pages.next(schema);
        }
        Ok((hits, Some(pages)))
    }

    /// All hits in the order of what `key` reads from each and its document. Of the others only that is kept.
    pub(crate) fn by_key(
        state: IndexState,
        schema: &IndexSchema,
        req: SearchRequest,
        key: &dyn Fn(&SearchHit) -> String,
        descending: bool,
    ) -> io::Result<(Vec<SearchHit>, Option<Self>)> {
        if req.group_by.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "group_by is not supported with paged hit iterators; use search",
            ));
        }
        schema.check_customer_filter(&req.filter)?;
        let (snap, hydrate, mut priv_schema) = match state.private_for(&req)?.cloned() {
            Some((ps, pschema)) => (ps, Some(state.primary), Some(pschema)),
            None => (state.primary, None, None),
        };
        let clock = req.clock();
        all_of(&snap, &clock).check_filter(&req)?;
        let (req, near, schema_without_synonyms) = {
            let eff = priv_schema.as_ref().unwrap_or(schema);
            with_near(&snap, eff, req, &clock)?
        };
        if let Some(no_syn) = schema_without_synonyms {
            priv_schema = Some(no_syn);
        }
        let mut pages = Self {
            snap,
            hydrate,
            priv_schema,
            req,
            near,
            passed: 0,
            left: None,
            size: FIRST_PAGE,
            rest: Rest::none_yet(),
        };
        let mut keyed = Vec::new();
        let key_schema = pages.priv_schema.clone().unwrap_or_else(|| schema.clone());
        loop {
            let found = pages.take(MOST_KEPT, &key_schema, &clock);
            if found.is_empty() {
                break;
            }
            pages.passed += found.len();
            for page in found.chunks(PAGE) {
                let (part, none) =
                    (all_of(&pages.snap, &clock).with_near(&pages.near), SearchedWords::none());
                let hits = if let Some(ref primary) = pages.hydrate {
                    let allow_first = clock.used_bytes() == 0;
                    let inner = if pages.req.include_docs {
                        SearchRequest { include_docs: false, ..pages.req.clone() }
                    } else {
                        pages.req.clone()
                    };
                    let mut h = read_hits(part, &key_schema, &inner, false, page, &none)?;
                    if pages.req.include_docs {
                        EngineCore::hydrate_private_hits_in(
                            primary,
                            &mut h,
                            &pages.req,
                            &clock,
                            allow_first,
                        )?;
                    }
                    h
                } else {
                    read_hits(part, &key_schema, &pages.req, false, page, &none)?
                };
                keyed.extend(hits.iter().map(key).zip(page.iter().copied()));
            }
        }
        let ticks = Ticks::new(&clock);
        crate::sort::stable_by(&mut keyed, |(a, _), (b, _)| {
            ticks.tick(1);
            if descending {
                b.cmp(a)
            } else {
                a.cmp(b)
            }
        });
        if let Rest::Ranked { hits, .. } = &mut pages.rest {
            *hits = keyed.into_iter().map(|(_, hit)| hit).collect::<Vec<_>>().into_iter();
        }
        pages.next(schema)
    }

    pub(crate) fn next(
        mut self,
        schema: &IndexSchema,
    ) -> io::Result<(Vec<SearchHit>, Option<Self>)> {
        // Each page is a search of its own.
        let clock = self.req.clock();
        loop {
            let eff_schema = self.priv_schema.as_ref().unwrap_or(schema).clone();
            let want = self.left.unwrap_or(self.size).min(self.size);
            self.size = (self.size * 2).min(PAGE);
            let mut page = self.take(want, &eff_schema, &clock);
            self.passed += page.len();
            if let Some(left) = &mut self.left {
                *left -= page.len();
            }
            let goes_on = matches!(self.rest, Rest::Ranked { last: false, .. });
            let ended = self.left == Some(0) || (page.len() < want && !goes_on);
            if let Some(id) = self.req.only_doc {
                page.retain(|h| h.ext_id == id);
                if page.is_empty() && !ended {
                    continue;
                }
            }
            if self.req.need_scores && has_score(&self.req.query) && !page.is_empty() {
                let (part, relevance) =
                    (all_of(&self.snap, &clock).with_near(&self.near), scored(&self.req));
                let mut hits: Vec<_> = page.iter_mut().map(|hit| (0, hit)).collect();
                read_scores(&[part], &mut hits, &|only, count| {
                    rank_only(part, &eff_schema, &relevance, only, count)
                });
            }
            let none = SearchedWords::none();
            let words = match &self.rest {
                Rest::Ranked { words, .. } => words,
                _ => &none,
            };
            let part = all_of(&self.snap, &clock).with_near(&self.near);
            let hits = if let Some(ref primary) = self.hydrate {
                let allow_first = clock.used_bytes() == 0;
                let inner = if self.req.include_docs {
                    SearchRequest { include_docs: false, ..self.req.clone() }
                } else {
                    self.req.clone()
                };
                let mut h = read_hits(part, &eff_schema, &inner, false, &page, words)?;
                if self.req.include_docs {
                    EngineCore::hydrate_private_hits_in(
                        primary,
                        &mut h,
                        &self.req,
                        &clock,
                        allow_first,
                    )?;
                }
                h
            } else {
                read_hits(part, &eff_schema, &self.req, false, &page, words)?
            };
            let ended = ended || self.req.only_doc.is_some();
            return Ok((hits, (!ended).then_some(self)));
        }
    }

    /// The next `want` hits. Fewer only at the end, or before `Rest::Ranked` ranks more.
    fn take(&mut self, want: usize, schema: &IndexSchema, clock: &Clock) -> Vec<InternalHit> {
        // Without a limit twice as many as all before, so that a search which goes on ranks seldom,
        // and one that stops soon ranks few hits for nothing.
        let more = self.left.unwrap_or(self.passed.saturating_mul(2)).max(want).min(MOST_KEPT);
        if let Rest::After(id) = self.rest {
            let descending = self.req.sort_by == SortBy::IdDesc;
            let (part, filter) = (all_of(&self.snap, clock), &self.req.filter);
            self.rest = Rest::ById(ById::after(Some(id), part, filter, descending, usize::MAX));
        }
        let (hits, words, last) = match &mut self.rest {
            Rest::Ranked { hits, words, last } => (hits, words, last),
            Rest::ById(hits) => return hits.take(want).collect(),
            Rest::After(_) => return Vec::new(),
        };
        if hits.len() == 0 && !*last {
            let (part, req, passed) =
                (all_of(&self.snap, clock).with_near(&self.near), &self.req, self.passed);
            let mut ranked = if req.sort.is_empty() {
                rank(part, schema, req, None, (passed, more), None, None)
            } else {
                let mut ranked = rank(
                    part,
                    schema,
                    &unsorted(req),
                    None,
                    (0, 0),
                    passed.checked_add(more),
                    None,
                );
                let matched = [*ranked.matched.take().unwrap_or_default()];
                let sorted = sort_one(part, schema, req, &matched, passed, more);
                ranked.hits = sorted.into_iter().map(|sorted| sorted.hit).collect();
                ranked
            };
            ranked.hits.shrink_to_fit();
            *last = ranked.hits.len() < more;
            *hits = ranked.hits.into_iter();
            *words = ranked.words;
        }
        hits.take(want).collect()
    }
}

/// The first `limit` hits of a search for all documents by ID alone, which needs no set of them. `None` for any
/// other search.
pub(super) fn all_by_id(
    part: Part<'_>,
    req: &SearchRequest,
    limit: usize,
) -> Option<Vec<InternalHit>> {
    let [sort] = &*req.sort else { return None };
    let last = match &*req.after {
        [] => None,
        [After::Id(last)] => Some(*last),
        _ => return None,
    };
    let is_plain = sort.by == By::Id
        && matches!(req.query, QueryKind::MatchAll)
        && req.filter.is_empty()
        && req.exclude_terms.is_empty()
        && req.facets.is_empty()
        && !req.need_facets
        && req.group_by.is_none()
        && !req.explain
        && req.offset == 0
        && part.only.is_none()
        && part.l0_excluded.is_none();
    // Deleted documents are passed one by one, and there can be many before the next hit.
    let few_dead = |(seg, dead): (&Arc<MmapSegment>, &SegmentTombstones)| {
        dead.len() * 8 <= u64::from(seg.meta.doc_count)
    };
    if !is_plain || !part.segments.iter().zip(part.tombstones).all(few_dead) {
        return None;
    }
    let hits = ById::after(last, part, &req.filter, sort.descending, limit);
    Some(hits.take(limit).collect())
}

/// All documents that a filter allows, in the order of their IDs.
struct ById {
    descending: bool,
    /// The segments, oldest first, then memory, each with its next document.
    sources: Vec<(usize, IdAndDoc, Source)>,
    last: Option<u64>,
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
    /// The caller takes `most` hits at most.
    fn after(
        last: Option<u64>,
        part: Part<'_>,
        filter: &FilterSpec,
        descending: bool,
        most: usize,
    ) -> Self {
        let Part { segments, tombstones, l0, clock, .. } = part;
        let ticks = &Ticks::new(clock);
        let is_after =
            |id: u64| last.is_none_or(|last| if descending { id < last } else { id > last });
        let mut sources = Vec::with_capacity(segments.len() + 1);
        let mut add = |seg_idx: usize, mut source: Source| {
            if let Some(first) = source.next() {
                sources.push((seg_idx, first, source));
            }
        };
        let filter_empty = filter.is_empty();
        let filter_flags = if filter_empty { FilterFlags::PLAIN } else { FilterFlags::of(filter) };
        for (i, (seg, dead)) in segments.iter().zip(tombstones).enumerate() {
            let filter = if filter_empty {
                None
            } else {
                resolve_filter_with_flags(seg, filter, filter_flags, ticks)
            };
            let few = seg.meta.doc_count / 8;
            let live = |d: &u32| !dead.contains(*d) && is_after(seg.external_id(*d));
            let sorted = |docs: &mut dyn Iterator<Item = u32>, most: usize| {
                Source::List(
                    top_k_by_ext_id(seg, std::iter::once(docs), most, !descending, ticks)
                        .into_iter(),
                )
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
        let mut in_memory: Vec<IdAndDoc> = Vec::new();
        for part in l0.read().iter() {
            let filter = TableFilter::new(part, filter, ticks);
            if let Some(places) = filter.included_places(part).filter(|p| p.len() < part.docs.len())
            {
                for &place in places {
                    ticks.tick(1);
                    let id = part.docs[place as usize].doc.id;
                    if is_after(id) && part.allows(place, &filter) {
                        in_memory.push((id, part.base + place));
                    }
                }
            } else {
                let ids = (0..).zip(&part.docs).map(|(place, d)| (d.doc.id, place));
                let wanted = ids.filter(|&(id, place)| {
                    ticks.tick(1);
                    is_after(id) && part.allows(place, &filter)
                });
                in_memory.extend(wanted.map(|(id, place)| (id, part.base + place)));
            }
        }
        let in_memory =
            ticks.first(in_memory, most, |a, b| if descending { b.cmp(a) } else { a.cmp(b) });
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
            if self.last != Some(ext_id) {
                self.last = Some(ext_id);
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
        last: Option<u64>,
        seg: &Arc<MmapSegment>,
        dead: &SegmentTombstones,
        filter: Option<CachedFilter>,
        descending: bool,
    ) -> Self {
        let end = seg.meta.doc_count as usize;
        let ranks = if let Some(last) = last {
            let (mut from, mut to) = (0, end);
            while from < to {
                let middle = from.midpoint(to);
                let id = seg.external_id(Self::doc_at(seg, middle));
                if id < last || id == last && !descending {
                    from = middle + 1;
                } else {
                    to = middle;
                }
            }
            if descending {
                0..from
            } else {
                from..end
            }
        } else {
            0..end
        };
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
    use crate::doc::FilterSpec;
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

    #[test]
    fn a_filter_whose_file_is_damaged_is_an_error() {
        let (dir, eng) = engine("damaged");
        eng.compact(1).unwrap();
        drop(eng);
        for entry in std::fs::read_dir(&dir).unwrap() {
            let file = entry.unwrap().path().join("roaring.bin");
            if file.is_file() {
                std::fs::write(file, b"damaged").unwrap();
            }
        }
        let eng = TalonEngine::open(&dir).unwrap();
        let filter = FilterSpec {
            exclude_statuses: Some(vec!["draft".to_owned()]),
            ..FilterSpec::default()
        };
        let req = SearchRequest { filter, need_scores: true, ..parse_query("policy", 20) };
        for sort_by in [SortBy::Relevance, SortBy::IdAsc, SortBy::YearDesc] {
            let req = SearchRequest { sort_by, ..req.clone() };
            assert!(eng.first_hits(req.clone(), None).is_err(), "{sort_by:?}");
            let by_title =
                |hit: &SearchHit| hit.doc.as_ref().map_or_else(String::new, |d| d.title.clone());
            let state = eng.state().unwrap();
            assert!(eng.first_hits_by(state, req, &by_title, false).is_err(), "{sort_by:?}");
        }
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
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
        for q in [
            "*",
            "* -nurse",
            "policy",
            "leave | nurse",
            "poli*",
            "*andb*",
            "\"nurse policy\"",
            "policey",
            "overtiem | nurse",
        ] {
            // Only the last two have words that need it.
            let allow_typos = q.starts_with("policey") || q.starts_with("overtiem");
            for filter in &filters {
                for sort_by in sorts {
                    let filter = filter.clone();
                    all.push(SearchRequest { filter, sort_by, allow_typos, ..parse_query(q, 20) });
                }
            }
        }
        let part = |q| parse_query(q, 20).query;
        for (any, none) in [
            (vec![part("\"nurse policy\""), part("leave")], vec![]),
            (vec![part("poli*"), part("nurse")], vec![part("\"nurse policy\"")]),
            (vec![], vec![part("\"nurse policy\"")]),
        ] {
            let (all_of, prefer) = (Vec::new(), Vec::new());
            let query = QueryKind::Combined { all: all_of, any, none, prefer, highlight: false };
            for sort_by in [SortBy::Relevance, SortBy::YearDesc] {
                all.push(SearchRequest { query: query.clone(), sort_by, ..Default::default() });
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
        let (hits, mut more) = eng.first_hits(req.clone(), limit).unwrap();
        let mut found: Vec<Row> = rows(hits).collect();
        while let Some(pages) = more {
            between();
            let (hits, after) = eng.next_hits(pages).unwrap();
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
            let whole: Vec<Row> = rows(eng.search_unclamped(&req).unwrap().hits).collect();
            largest = largest.max(whole.len());
            assert!(!req.allow_typos || whole.len() > PAGE / 4, "{req:?}");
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
            // Behind the limit or within it.
            let Some(second) = whole.get(1) else { continue };
            (req.only_doc, req.need_scores) = (Some(second.0), true);
            for (limit, want) in [(1, vec![]), (2, vec![second.0])] {
                let got = all_pages(&eng, &req, Some(limit), || ());
                let got: Vec<u64> = got.into_iter().map(|r| r.0).collect();
                assert_eq!(got, want, "{limit} {req:?}");
            }
        }
        assert!(largest > 4 * PAGE);
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Batches move one document out of a customer and another in, so each state has exactly one.
    #[test]
    fn a_scan_beside_writes_sees_whole_batches() {
        let (dir, eng) = engine("batches");
        let batch = |round: u64| -> Vec<DocInput> {
            let place = |id: u64| if (id + round).is_multiple_of(2) { 77 } else { 78 };
            // More documents make the step between memory and segments a long one.
            let others = (100_000..101_000).map(|id| doc(id, round));
            [1, 2]
                .map(|id| DocInput { tenant_id: place(id), ..doc(id, round) })
                .into_iter()
                .chain(others)
                .collect()
        };
        eng.upsert_batch_live(batch(0)).unwrap();
        eng.flush_l0(1).unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                for round in 1..=60 {
                    eng.upsert_batch_live(batch(round)).unwrap();
                }
                done.store(true, std::sync::atomic::Ordering::Release);
            });
            let filter = FilterSpec { tenant_id: Some(77), ..FilterSpec::default() };
            let req = SearchRequest { filter, ..parse_query("*", 20) };
            while !done.load(std::sync::atomic::Ordering::Acquire) {
                for limit in [Some(5), None] {
                    assert_eq!(all_pages(&eng, &req, limit, || ()).len(), 1);
                }
            }
        });
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A pattern stands for the same words on every page, also for one that only a deleted document
    /// had, and not for one that came later.
    #[test]
    fn a_pattern_means_the_same_on_every_page() {
        let dir = std::env::temp_dir().join(format!("talon_pages_words_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let eng = TalonEngine::open_or_create(&dir, IndexSchema::default()).unwrap();
        let with =
            |id: u64, title: &str| DocInput { id, title: title.into(), ..DocInput::default() };
        let titles = |id: u64| if id % 2 == 0 { "policy" } else { "menu man" };
        eng.upsert_batch_live((1..=3_000).map(|id| with(id, titles(id))).collect()).unwrap();
        // It has the stem of `policy`.
        eng.upsert_live(with(9_000, "policies")).unwrap();
        eng.delete_live(9_000).unwrap();
        for q in ["policie*", "menu*"] {
            let req = parse_query(q, 20);
            let whole = all_pages(&eng, &req, None, || ());
            assert_eq!(whole.len(), 1_500, "{q}");
            let mut id = 9_000;
            let paged = all_pages(&eng, &req, None, || {
                id += 1;
                eng.upsert_live(with(id, "unrelated menus men")).unwrap();
            });
            assert!(id > 9_001);
            assert_eq!(paged, whole, "{q}");
            eng.delete_batch_live(&(9_001..=id).collect::<Vec<_>>()).unwrap();
        }
        // `leaving` has the stem of `leave`. It gets into a title only after the search has begun.
        eng.upsert_live(with(9_998, "leave")).unwrap();
        eng.upsert_live(DocInput { body: "leaving".into(), ..with(9_997, "") }).unwrap();
        let before = eng.snap.load_full();
        eng.upsert_live(with(9_996, "leaving")).unwrap();
        for (state, found) in [(before, 0), (eng.snap.load_full(), 2)] {
            for q in ["@title leaving*", "@title *eavin*", "@title leavinh~1"] {
                let (segments, dead) = (&state.segments, &state.tombstones);
                let req = parse_query(q, 20);
                let r = crate::query::execute_search_multi(
                    segments,
                    dead,
                    &state.l0,
                    eng.schema(),
                    &req,
                    false,
                )
                .unwrap();
                assert_eq!(r.hits.len(), found, "{q}");
            }
        }
        let snap = eng.snap.load_full();
        eng.upsert_live(with(9_999, "policing")).unwrap();
        let fields = parse_query("x", 1).query.field_mask();
        let clock = Clock::new(Some(0), None);
        let ticks = Ticks::new(&clock);
        snap.l0.stems_with_infix("licing", fields, &ticks, |stem| panic!("{stem}"));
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
            let whole: Vec<Row> = rows(eng.search_unclamped(&req).unwrap().hits).collect();
            for far in [6_900, 4_000_000_000_000, usize::MAX] {
                req.offset = far;
                for limit in [Some(10), None] {
                    assert_eq!(all_pages(&eng, &req, limit, || ()), [], "{far} {req:?}");
                }
                assert!(eng.search_unclamped(&req).unwrap().hits.is_empty(), "{far} {req:?}");
                req.offset = 0;
                let limited = SearchRequest { limit: far, ..req.clone() };
                let found: Vec<Row> = rows(eng.search_unclamped(&limited).unwrap().hits).collect();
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
            let before: Vec<Row> = rows(eng.search_unclamped(&req).unwrap().hits).collect();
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
                let (_, more) = eng.first_hits(parse_query(q, 20), None).unwrap();
                eng.upsert_live(doc(1, 9)).unwrap();
                assert!(kept.upgrade().is_some());
                if read_all {
                    let mut more = more;
                    while let Some(pages) = more {
                        more = eng.next_hits(pages).unwrap().1;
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

//! Finds the IDs of all documents that a search matches, without ranking them.

use super::combined::{search_memory, search_segment};
use super::cursor::{PostingCursor, ScoredMeta};
use super::expand::{expand_everywhere, Expanded, Lookup, Pattern};
use super::filter::{
    build_excluded_bitmap, doc_range, filter_doc_bounds, resolve_filter_cached, DocCollector,
};
use super::pages::all_of;
use super::phrase::search_l1_phrase_scored;
use super::plan::{Plan, Planner};
use super::{documents, has_work_for_threads, near, Cutoff};
use crate::analyzer::{lowercase, Analyzer};
use crate::clock::{ActiveBudget, Clock, Ticks, MOST_SCORES};
use crate::codec::DecodedPosBlock;
use crate::combined::{needs_cjk_fuzzy_plan, prepare_request};
use crate::doc::{FieldMask, FieldWeights, QueryKind, SearchRequest, SimilarWords, SortBy};
use crate::memtable::{count_field_tfs, L0Exclude, L0Hit, L0Memtable};
use crate::own::bits::Words;
use crate::packing::{BitPacker, BitPacker4x};
use crate::schema::IndexSchema;
use crate::segment::{ByIdRank, CachedFilter, MmapSegment, SegmentTombstones};
use crate::{EngineCore, EngineSnapshot};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use serde::Serialize;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::sync::Arc;

/// IDs that a segment reads at once, and that all together hand out at once.
const BLOCK: usize = 4_096;
/// Documents whose text IDs one thread reads at once. Each can have 512 bytes.
const TEXTS: usize = 64;
/// Ranked string IDs hydrated per batch when streaming scored text-ID results.
const SCORED_TEXT_BATCH: usize = 256;
/// With fewer matches than one in this many documents, sorting them is faster than going through all
/// documents in the order of their IDs.
const FEW: u64 = 64;
/// With so many more documents in a list than are still possible, each of those is looked up in it.
const LEAP: u64 = 32;

/// The IDs of all documents that a search matches, from one state of the index. Keeps a bit for each
/// document and works the IDs out as they are read. Until it is dropped, that state stays on disk.
pub struct MatchingIds {
    total: u64,
    /// How many IDs are still to be read, without those in `ready`.
    left: u64,
    similar: Vec<SimilarWords>,
    /// Whether `write_json` has begun, and whether it has written an ID.
    started: bool,
    follows: bool,
    /// Numbers that were read and did not fit in the last piece.
    ready: std::vec::IntoIter<u64>,
    /// About how many bytes a text ID takes as JSON.
    text_bytes: usize,
    ids: Ids,
}

enum Ids {
    Numbers(Vec<Source>),
    Texts {
        segments: Vec<(Arc<MmapSegment>, RoaringBitmap)>,
        /// The documents in memory, and the slots of those that match.
        memory: Option<(Arc<L0Memtable>, Vec<u32>)>,
        /// For an answer that is read whole. Who reads it in pieces stops when it takes too long.
        budget: ActiveBudget,
    },
    ScoredNumbers {
        ids: Vec<u64>,
        scores: Vec<f32>,
        id_at: usize,
        score_at: usize,
        in_scores: bool,
    },
    ScoredTexts {
        snap: Arc<EngineSnapshot>,
        /// Compact `(seg_idx, internal_doc)` locations in descending score order.
        locs: Vec<(usize, u32)>,
        scores: Vec<f32>,
        loc_at: usize,
        kept_scores: usize,
        score_at: usize,
        batch: VecDeque<String>,
        budget: ActiveBudget,
        in_scores: bool,
    },
}

/// What comes before the IDs in an answer.
#[derive(Serialize)]
struct Head<'a> {
    total_hits: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    scores: Option<&'a [f32]>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    similar_words: &'a [SimilarWords],
}

impl fmt::Debug for MatchingIds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut f = f.debug_struct("MatchingIds");
        f.field("total", &self.total).field("left", &self.left).finish_non_exhaustive()
    }
}

impl MatchingIds {
    pub(crate) fn find(
        engine: &EngineCore,
        req: &SearchRequest,
        limit: Option<u64>,
    ) -> io::Result<Self> {
        let schema = engine.schema();
        let texts = engine.mapper().has_string_ids();
        let snap = engine.snap.load_full();
        #[cfg(not(target_family = "wasm"))]
        let started = std::time::Instant::now();
        let whole_clock = req.clock();
        let clock = &whole_clock;
        let (segments, dead, l0) = (snap.segments(), snap.tombstones(), &snap.l0);
        all_of(&snap, clock).check_filter(req)?;
        let part = [all_of(&snap, clock)];
        let demoted = req
            .allow_typos
            .then(|| super::demote_dead_prefer_exact_prefixes(&part, schema, req))
            .flatten();
        let req_ref = demoted.as_ref().unwrap_or(req);
        let prepared = prepare_request(req_ref, schema, super::typed::is_on(schema, req_ref))?;
        let (req, exec_schema) = match prepared.as_deref() {
            Some(p) => {
                (Cow::Borrowed(&p.req), p.schema_without_synonyms.as_ref().unwrap_or(schema))
            }
            None => (Cow::Borrowed(req_ref), schema),
        };
        let near::Found { near, similar, apart } =
            if req.allow_typos { near::find(&part, schema, &req)? } else { near::Found::default() };
        let req = apart.map_or(req, Cow::Owned);
        let analyzer = Analyzer::new(exec_schema.language);
        let excluded: Vec<String> =
            req.exclude_terms.iter().map(|t| analyzer.stem_owned(t)).collect();
        let wanted = Wanted::of(&req, exec_schema, segments, l0, clock, &near);
        let memory = in_memory(&wanted, &req, l0, clock, &excluded, texts);

        let search = |(i, (seg, dead)): (usize, (&Arc<MmapSegment>, &SegmentTombstones))| {
            (Arc::clone(seg), matching_docs(&wanted, &req, clock, i, seg, dead, &excluded))
        };
        #[cfg(target_family = "wasm")]
        let found: Vec<_> = segments.iter().zip(dead).enumerate().map(search).collect();
        #[cfg(not(target_family = "wasm"))]
        let found: Vec<_> = {
            let parts = segments.par_iter().zip(dead).enumerate();
            if has_work_for_threads(segments) {
                parts.map(|x| clock.thread(|| search(x))).collect()
            } else {
                segments.iter().zip(dead).enumerate().map(search).collect()
            }
        };
        let total = found.iter().map(|(_, docs)| docs.len()).sum::<u64>() + memory.len() as u64;
        let left = limit.map_or(total, |l| l.min(total));
        #[cfg(not(target_family = "wasm"))]
        let budget = whole_clock.into_active_budget(started);
        #[cfg(target_family = "wasm")]
        let budget = whole_clock.into_active_budget();
        let ids = match memory {
            // Counting alone keeps nothing.
            InMemory::Texts(_) if left == 0 => {
                Ids::Texts { segments: Vec::new(), memory: None, budget }
            }
            InMemory::Numbers(_) if left == 0 => Ids::Numbers(Vec::new()),
            InMemory::Texts(slots) => {
                // The last comes first, as they are taken from the end.
                let segments = found.into_iter().rev().filter(|(_, docs)| !docs.is_empty());
                let memory = (!slots.is_empty()).then(|| (Arc::clone(l0), slots));
                Ids::Texts { segments: segments.collect(), memory, budget }
            }
            InMemory::Numbers(ids) => {
                let mut sources = Vec::with_capacity(found.len() + 1);
                for (segment, docs) in found.into_iter().filter(|(_, docs)| !docs.is_empty()) {
                    // So that nothing can be wrong once a part of the list is sent.
                    segment.check_ids()?;
                    sources.push(Source::of(segment, docs));
                }
                sources.push(Source { ahead: ids, at: 0, rest: Rest::Nothing });
                Ids::Numbers(sources)
            }
        };
        let ready = Vec::new().into_iter();
        Ok(Self {
            total,
            left,
            similar,
            started: false,
            follows: false,
            ready,
            text_bytes: 40,
            ids,
        })
    }

    /// Finds matching IDs ranked by descending BM25F relevance score, keeping parallel `scores`.
    pub(crate) fn find_scored(
        engine: &EngineCore,
        req: &SearchRequest,
        limit: Option<u64>,
    ) -> io::Result<Self> {
        let schema = engine.schema();
        let texts = engine.mapper().has_string_ids();
        let snap = engine.snap.load_full();
        let (segments, dead, l0) = (snap.segments(), snap.tombstones(), &snap.l0);
        // One document is ranked for a limit of 0, which still gives the total.
        let most =
            limit.filter(|&most| most <= MOST_SCORES as u64).map(|most| most.max(1) as usize);
        let scored_req = SearchRequest {
            limit: most.unwrap_or(MOST_SCORES),
            offset: 0,
            include_docs: false,
            need_exact_total: true,
            need_facets: false,
            facets: crate::own::Few::default(),
            sort: crate::own::Few::default(),
            after: crate::own::Few::default(),
            sort_by: SortBy::Relevance,
            explain: false,
            profile: false,
            suggest_spelling: false,
            ..req.clone()
        };
        #[cfg(not(target_family = "wasm"))]
        let started = std::time::Instant::now();
        let clock = scored_req.clock();
        let (mut ranked_hits, total, similar) =
            super::rank_scored_ids(segments, dead, l0, schema, &scored_req, most, &clock)?;
        if limit == Some(0) {
            ranked_hits.clear();
        }
        let clean_score = |s: f32| if s.is_finite() { s } else { 0.0 };
        let (ids, left) = if texts {
            let (locs, scores) = crate::checked::whole(|| -> io::Result<_> {
                let ticks = (ranked_hits.len() > crate::clock::LONG).then(|| Ticks::new(&clock));
                let mut locs = Vec::with_capacity(ranked_hits.len());
                let mut scores = Vec::with_capacity(ranked_hits.len());
                for (i, h) in ranked_hits.into_iter().enumerate() {
                    if let Some(ref t) = ticks {
                        t.turn(i);
                    }
                    locs.push((h.seg_idx, h.internal_doc));
                    scores.push(clean_score(h.score));
                }
                Ok((locs, scores))
            })?;
            #[cfg(not(target_family = "wasm"))]
            let budget = clock.into_active_budget(started);
            #[cfg(target_family = "wasm")]
            let budget = clock.into_active_budget();
            let left = locs.len() as u64;
            (
                Ids::ScoredTexts {
                    snap,
                    locs,
                    scores,
                    loc_at: 0,
                    kept_scores: 0,
                    score_at: 0,
                    batch: VecDeque::new(),
                    budget,
                    in_scores: false,
                },
                left,
            )
        } else {
            let (ids, scores) = crate::checked::whole(|| -> io::Result<_> {
                let ticks = (ranked_hits.len() > crate::clock::LONG).then(|| Ticks::new(&clock));
                let mut ids = Vec::with_capacity(ranked_hits.len());
                let mut scores = Vec::with_capacity(ranked_hits.len());
                for (i, h) in ranked_hits.into_iter().enumerate() {
                    if let Some(ref t) = ticks {
                        t.turn(i);
                    }
                    ids.push(h.ext_id);
                    scores.push(clean_score(h.score));
                }
                Ok((ids, scores))
            })?;
            let left = ids.len() as u64;
            (Ids::ScoredNumbers { ids, scores, id_at: 0, score_at: 0, in_scores: false }, left)
        };
        Ok(Self {
            total,
            left,
            similar,
            started: false,
            follows: false,
            ready: Vec::new().into_iter(),
            text_bytes: 40,
            ids,
        })
    }

    /// How many documents match. More than there are IDs when the caller set a limit.
    pub const fn total(&self) -> u64 {
        self.total
    }

    /// How many IDs are still to be read.
    pub fn left(&self) -> u64 {
        self.left + self.ready.len() as u64
    }

    /// Whether the IDs are texts, for `read_texts`. Otherwise they are numbers, for `read_numbers`.
    pub const fn are_texts(&self) -> bool {
        matches!(self.ids, Ids::Texts { .. } | Ids::ScoredTexts { .. })
    }

    /// Whether parallel BM25F relevance `scores` are carried alongside ranked IDs.
    pub const fn has_scores(&self) -> bool {
        matches!(self.ids, Ids::ScoredNumbers { .. } | Ids::ScoredTexts { .. })
    }

    /// Adds the next IDs to `out` (in rising order when unranked, or descending score order when scored).
    pub fn read_numbers(&mut self, out: &mut Vec<u64>) {
        if self.ready.len() > 0 {
            out.extend(self.ready.by_ref());
            return;
        }
        if let Ids::ScoredNumbers { ids, id_at, .. } = &mut self.ids {
            if *id_at < ids.len() {
                let end = (*id_at + BLOCK).min(ids.len());
                out.extend_from_slice(&ids[*id_at..end]);
                self.left -= (end - *id_at) as u64;
                *id_at = end;
            }
            return;
        }
        let Ids::Numbers(sources) = &mut self.ids else { return };
        if self.left == 0 {
            return;
        }
        let start = out.len();
        let most = usize::try_from(self.left).unwrap_or(usize::MAX);
        merge_block(sources, out, most.min(BLOCK));
        out.truncate(start.saturating_add(most));
        debug_assert!(out.len() > start);
        self.left -= (out.len() - start) as u64;
    }

    /// Hydrates the next bounded batch of ranked text IDs in segment/block order while
    /// preserving descending rank order and compacting parallel `scores` if any L0 key is absent.
    fn fill_scored_text_batch(&mut self) -> io::Result<()> {
        let Ids::ScoredTexts { snap, locs, scores, loc_at, kept_scores, batch, budget, .. } =
            &mut self.ids
        else {
            return Ok(());
        };
        while batch.is_empty() && *loc_at < locs.len() {
            let start = *loc_at;
            let end = (start + SCORED_TEXT_BATCH).min(locs.len());
            let chunk = &locs[start..end];
            let mut order: Vec<usize> = (0..chunk.len()).collect();
            crate::sort::unstable_by(&mut order, |&a, &b| chunk[a].cmp(&chunk[b]));
            let mut keys: Vec<Option<String>> = vec![None; chunk.len()];
            let (segments, l0) = (snap.segments(), &snap.l0);
            budget.run(|clock| {
                let ticks = Ticks::new(clock);
                for i in order {
                    ticks.look();
                    let (seg_idx, internal_doc) = chunk[i];
                    let key = if seg_idx == usize::MAX {
                        l0.key_at(internal_doc)
                    } else {
                        Some(segments[seg_idx].key_by_internal_id(internal_doc)?)
                    };
                    keys[i] = key;
                }
                Ok(())
            })?;
            for (i, key) in keys.into_iter().enumerate() {
                if let Some(key) = key {
                    batch.push_back(key);
                    scores[*kept_scores] = scores[start + i];
                    *kept_scores += 1;
                } else {
                    self.left -= 1;
                }
            }
            *loc_at = end;
            if *loc_at == locs.len() {
                scores.truncate(*kept_scores);
            }
        }
        Ok(())
    }

    /// Adds the next IDs to `out`. None when all were read.
    pub fn read_texts(&mut self, out: &mut Vec<String>) -> io::Result<()> {
        if matches!(self.ids, Ids::ScoredTexts { .. }) {
            self.fill_scored_text_batch()?;
            if let Ids::ScoredTexts { batch, .. } = &mut self.ids {
                let n = batch.len();
                out.extend(batch.drain(..));
                self.left -= n as u64;
            }
            return Ok(());
        }
        let next = self.next_texts(usize::MAX)?;
        self.pass_texts(next.len());
        out.extend(next.into_iter().flatten());
        Ok(())
    }

    /// The next text IDs, up to `most` of them and not all. They stay the next ones until `pass_texts`.
    fn next_texts(&self, most: usize) -> io::Result<Vec<Option<String>>> {
        let Ids::Texts { segments, memory, .. } = &self.ids else { return Ok(Vec::new()) };
        let most = most.min(usize::try_from(self.left).unwrap_or(usize::MAX));
        if let Some((l0, slots)) = memory {
            // Before the others, as they need more memory for as long as they are not read.
            let next = slots.iter().rev().take(most.min(16 * TEXTS));
            return Ok(next.map(|&slot| l0.key_at(slot)).collect());
        }
        let Some((seg, docs)) = segments.last() else { return Ok(Vec::new()) };
        #[cfg(target_family = "wasm")]
        {
            let next: Vec<u32> = docs.iter().take(most.min(TEXTS)).collect();
            next.iter().map(|&d| seg.key_by_internal_id(d).map(Some)).collect()
        }
        #[cfg(not(target_family = "wasm"))]
        {
            // In the order they are stored in, so each block of documents is unpacked once.
            let threads = rayon::current_num_threads().min(most / TEXTS + 1);
            let next: Vec<u32> = docs.iter().take(most.min(TEXTS * threads)).collect();
            if threads == 1 {
                return next.iter().map(|&d| seg.key_by_internal_id(d).map(Some)).collect();
            }
            next.par_iter()
                .with_min_len(TEXTS)
                .map(|&d| seg.key_by_internal_id(d).map(Some))
                .collect()
        }
    }

    /// Goes past the first `count` of `next_texts`.
    fn pass_texts(&mut self, count: usize) {
        let Ids::Texts { segments, memory, .. } = &mut self.ids else { return };
        if count == 0 {
            return;
        }
        self.left -= count as u64;
        if let Some((_, slots)) = memory {
            slots.truncate(slots.len() - count);
            if slots.is_empty() {
                *memory = None;
            }
        } else if let Some((_, docs)) = segments.last_mut() {
            if let Some(last) = docs.select(count as u32 - 1) {
                docs.remove_range(..=last);
            }
            if docs.is_empty() {
                segments.pop();
            }
        }
    }

    /// What comes before the IDs, as in `{"total_hits":3}`, with the near words if there are any.
    pub fn head_json(&self) -> Vec<u8> {
        let head = Head { total_hits: self.total, scores: None, similar_words: &self.similar };
        serde_json::to_vec(&head).unwrap_or_default()
    }

    /// Adds the next piece of `{"total_hits":3,"ids":[1,2,3]}` (plus `"scores":[...]` when scored)
    /// to `out`, which is then no longer than `most` bytes. Returns whether there is more.
    pub fn write_json(&mut self, out: &mut Vec<u8>, most: usize) -> io::Result<bool> {
        self.write_json_in_time(out, most, None)
    }

    fn write_json_in_time(
        &mut self,
        out: &mut Vec<u8>,
        most: usize,
        ticks: Option<&Ticks<'_>>,
    ) -> io::Result<bool> {
        if !std::mem::replace(&mut self.started, true) {
            out.extend(self.head_json());
            out.pop();
            out.extend(b",\"ids\":[");
        }
        if self.has_scores() {
            return self.write_scored(out, most);
        }
        // The end needs room, too.
        let most = most - 2;
        let has_more = if self.are_texts() {
            self.write_texts(out, most, ticks)?
        } else {
            self.write_numbers(out, most)
        };
        if !has_more {
            out.extend(b"]}");
        }
        Ok(has_more)
    }

    /// Streams `ids` followed by `],"scores":[...` and closing `]}` within `most` bytes per piece.
    fn write_scored(&mut self, out: &mut Vec<u8>, most: usize) -> io::Result<bool> {
        if matches!(self.ids, Ids::ScoredTexts { .. }) {
            return self.write_scored_texts(out, most);
        }
        let end_room = most.saturating_sub(2);
        let sep = b"],\"scores\":[";
        let too_small = || {
            io::Error::new(io::ErrorKind::InvalidInput, "piece size too small for next scored ID")
        };
        if let Ids::ScoredNumbers { ids, scores, id_at, score_at, in_scores } = &mut self.ids {
            if !*in_scores {
                while *id_at < ids.len() {
                    let before = out.len();
                    if self.follows {
                        out.push(b',');
                    }
                    push_number(out, ids[*id_at]);
                    if out.len() > most {
                        out.truncate(before);
                        return if before == 0 { Err(too_small()) } else { Ok(true) };
                    }
                    self.follows = true;
                    *id_at += 1;
                    self.left -= 1;
                }
                if out.len() + sep.len() > end_room {
                    return if out.is_empty() { Err(too_small()) } else { Ok(true) };
                }
                out.extend_from_slice(sep);
                *in_scores = true;
                self.follows = false;
            }
            while *score_at < scores.len() {
                let before = out.len();
                if self.follows {
                    out.push(b',');
                }
                let _ = serde_json::to_writer(&mut *out, &scores[*score_at]);
                if out.len() > end_room {
                    out.truncate(before);
                    return if before == 0 { Err(too_small()) } else { Ok(true) };
                }
                self.follows = true;
                *score_at += 1;
            }
            out.extend_from_slice(b"]}");
        }
        Ok(false)
    }

    /// Streams scored string IDs hydrated lazily in bounded batches, then `],"scores":[...]}`.
    fn write_scored_texts(&mut self, out: &mut Vec<u8>, most: usize) -> io::Result<bool> {
        let end_room = most.saturating_sub(2);
        let sep = b"],\"scores\":[";
        let too_small = || {
            io::Error::new(io::ErrorKind::InvalidInput, "piece size too small for next scored ID")
        };
        if !matches!(self.ids, Ids::ScoredTexts { in_scores: true, .. }) {
            loop {
                self.fill_scored_text_batch()?;
                let Ids::ScoredTexts { batch, .. } = &mut self.ids else { unreachable!() };
                let Some(front) = batch.front() else {
                    break;
                };
                let before = out.len();
                if self.follows {
                    out.push(b',');
                }
                let _ = serde_json::to_writer(&mut *out, front);
                if out.len() > most {
                    out.truncate(before);
                    return if before == 0 { Err(too_small()) } else { Ok(true) };
                }
                batch.pop_front();
                self.follows = true;
                self.left -= 1;
            }
            if out.len() + sep.len() > end_room {
                return if out.is_empty() { Err(too_small()) } else { Ok(true) };
            }
            out.extend_from_slice(sep);
            if let Ids::ScoredTexts { in_scores, .. } = &mut self.ids {
                *in_scores = true;
            }
            self.follows = false;
        }
        let Ids::ScoredTexts { scores, score_at, .. } = &mut self.ids else { unreachable!() };
        while *score_at < scores.len() {
            let before = out.len();
            if self.follows {
                out.push(b',');
            }
            let _ = serde_json::to_writer(&mut *out, &scores[*score_at]);
            if out.len() > end_room {
                out.truncate(before);
                return if before == 0 { Err(too_small()) } else { Ok(true) };
            }
            self.follows = true;
            *score_at += 1;
        }
        out.extend_from_slice(b"]}");
        Ok(false)
    }

    /// Adds an ID as JSON if it fits.
    fn write_id(&mut self, out: &mut Vec<u8>, most: usize, id: impl FnOnce(&mut Vec<u8>)) -> bool {
        let before = out.len();
        if self.follows {
            out.push(b',');
        }
        id(out);
        if out.len() > most {
            out.truncate(before);
            return false;
        }
        self.follows = true;
        true
    }

    fn write_numbers(&mut self, out: &mut Vec<u8>, most: usize) -> bool {
        while self.read_ahead() {
            while let Some(&n) = self.ready.as_slice().first() {
                if !self.write_id(out, most, |out| push_number(out, n)) {
                    return true;
                }
                self.ready.next();
            }
        }
        false
    }

    fn write_texts(
        &mut self,
        out: &mut Vec<u8>,
        most: usize,
        ticks: Option<&Ticks<'_>>,
    ) -> io::Result<bool> {
        while self.left > 0 {
            if let Some(ticks) = ticks {
                ticks.look();
            }
            // About as many as fit, as those that do not are read again.
            let next = self.next_texts(most.saturating_sub(out.len()) / self.text_bytes + 1)?;
            let (before, mut written) = (out.len(), 0);
            for text in &next {
                let fits = text.as_ref().is_none_or(|text| {
                    self.write_id(out, most, |out| {
                        let _ = serde_json::to_writer(out, text);
                    })
                });
                if !fits {
                    break;
                }
                written += 1;
            }
            if let Some(bytes) = (out.len() - before).checked_div(written) {
                self.text_bytes = bytes.max(1);
            }
            self.pass_texts(written);
            if written < next.len() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether there are numbers in `ready`, after a look for more.
    fn read_ahead(&mut self) -> bool {
        if self.ready.len() == 0 && self.left > 0 {
            let mut next = Vec::new();
            self.read_numbers(&mut next);
            self.ready = next.into_iter();
        }
        self.ready.len() > 0
    }

    /// Adds the next numbers in the packed form, as `write_json` does.
    pub fn write_packed(&mut self, out: &mut Vec<u8>, most: usize) -> bool {
        while self.read_ahead() {
            let room = most.saturating_sub(out.len()) / 8;
            if room == 0 {
                return true;
            }
            out.extend(self.ready.by_ref().take(room).flat_map(u64::to_le_bytes));
        }
        false
    }

    /// The start of the packed form, in whole numbers of 8 bytes: how many bytes of JSON follow, then
    /// the head JSON (including `scores` for scored numeric IDs) with spaces after it. The IDs come next,
    /// 8 bytes each. All low byte first.
    pub fn packed_head(&self) -> Vec<u64> {
        let scores = match &self.ids {
            Ids::ScoredNumbers { scores, id_at, .. } => {
                let emitted = id_at.saturating_sub(self.ready.len());
                Some(&scores[emitted..])
            }
            _ => None,
        };
        let head = Head { total_hits: self.total, scores, similar_words: &self.similar };
        pack_json(serde_json::to_vec(&head).unwrap_or_default())
    }

    /// The whole answer as `packed_head` says. With text IDs, the JSON has the IDs and none follow.
    pub fn into_packed(mut self) -> io::Result<Vec<u64>> {
        if !self.are_texts() {
            let mut all = self.packed_head();
            all.reserve_exact(self.left() as usize + BLOCK);
            while self.left() > 0 {
                self.read_numbers(&mut all);
            }
            return Ok(all);
        }
        let mut json = Vec::new();
        if let Ids::Texts { budget, .. } = &self.ids {
            budget.clone().run(|clock| {
                self.write_json_in_time(&mut json, usize::MAX, Some(&Ticks::new(clock)))
            })?;
        } else {
            while self.write_json(&mut json, usize::MAX)? {}
        }
        Ok(pack_json(json))
    }
}

/// An answer in the packed form that is only JSON.
pub fn pack_json(mut json: Vec<u8>) -> Vec<u64> {
    json.resize(json.len().next_multiple_of(8), b' ');
    let (words, _) = json.as_chunks::<8>();
    let words = words.iter().map(|w| u64::from_ne_bytes(*w));
    std::iter::once((json.len() as u64).to_le()).chain(words).collect()
}

/// Writes a whole number as text.
#[inline]
pub fn push_number(out: &mut Vec<u8>, mut n: u64) {
    let mut digits = [0u8; 20];
    let mut p = digits.len();
    loop {
        p -= 1;
        digits[p] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[p..]);
}

/// What a document must have to match.
enum Wanted {
    Everything,
    Nothing,
    /// One word of each of these groups.
    Words(Vec<Vec<String>>),
    /// The same, with the words that patterns stand for. They are looked up in each segment already.
    Found(Expanded),
    Phrase(Vec<String>, u32, Vec<bool>),
    /// The parts of a combined search, or a phrase with cut ends.
    Planned(Plan),
}

impl Wanted {
    /// Reads the words as `rank` does.
    fn of(
        req: &SearchRequest,
        schema: &IndexSchema,
        segments: &[Arc<MmapSegment>],
        l0: &L0Memtable,
        clock: &Clock,
        near: &near::Near,
    ) -> Self {
        let analyzer = Analyzer::new(schema.language);
        let mask = req.query.field_mask();
        let expand = |patterns: &[Pattern<'_>]| {
            let look = Lookup::new(clock);
            Self::Found(expand_everywhere(
                segments, l0, &look, patterns, true, mask, 1, None, false,
            ))
        };
        match &req.query {
            QueryKind::MatchAll => Self::Everything,
            QueryKind::Combined { .. }
            | QueryKind::Phrase { open_start: true, .. }
            | QueryKind::Phrase { open_end: true, .. }
            | QueryKind::Prefix { prefer_exact: true, .. } => {
                let planner = Planner {
                    segments,
                    l0,
                    clock,
                    schema,
                    analyzer,
                    documents: documents(segments, l0).max(1) as u32,
                    customer: None,
                    weights: req.field_weights,
                    near: false,
                    counted: None,
                    keep: false,
                    similar: Some(near),
                };
                Self::Planned(planner.plan(&req.query, &mut Vec::new()))
            }
            QueryKind::Fuzzy { term, max_dist, .. } if needs_cjk_fuzzy_plan(term, *max_dist) => {
                let planner = Planner {
                    segments,
                    l0,
                    clock,
                    schema,
                    analyzer,
                    documents: documents(segments, l0).max(1) as u32,
                    customer: None,
                    weights: req.field_weights,
                    near: false,
                    counted: None,
                    keep: false,
                    similar: Some(near),
                };
                Self::Planned(planner.plan(&req.query, &mut Vec::new()))
            }
            QueryKind::Phrase { terms, .. } if terms.is_empty() => Self::Nothing,
            QueryKind::Phrase { terms, slop, cjk_cont, .. } => Self::Phrase(
                terms.iter().map(|t| analyzer.stem_owned(t)).collect(),
                *slop,
                cjk_cont.clone(),
            ),
            QueryKind::Terms { terms, .. } if terms.is_empty() => Self::Nothing,
            QueryKind::Terms { terms, require_all, .. } => {
                let stems = |term: &String| {
                    let word = lowercase(term);
                    let mut stems = schema.synonyms.stems(&word, analyzer);
                    if let Some(list) = near.get(&word) {
                        stems.extend(list.iter().map(|(stem, _)| stem.clone()));
                    }
                    stems
                };
                let mut groups: Vec<Vec<String>> = terms.iter().map(stems).collect();
                if !*require_all {
                    groups = vec![groups.concat()];
                }
                for group in &mut groups {
                    crate::sort::unstable(group);
                    group.dedup();
                }
                Self::Words(groups)
            }
            QueryKind::Prefix { prefix, .. } => expand(&[Pattern::Prefix(&lowercase(prefix))]),
            QueryKind::Infix { needle, .. } => expand(&[Pattern::Parts(&[lowercase(needle)])]),
            QueryKind::InfixTerms { needles, require_all, .. } => {
                let mut parts: Vec<String> = needles.iter().map(|n| lowercase(n)).collect();
                crate::sort::unstable(&mut parts);
                parts.dedup();
                if parts.is_empty() || *require_all && parts.iter().any(String::is_empty) {
                    return Self::Nothing;
                }
                let each: Vec<_> = if *require_all {
                    parts
                        .iter()
                        .map(|p| Pattern::InfixTerms { parts: std::slice::from_ref(p), analyzer })
                        .collect()
                } else {
                    vec![Pattern::InfixTerms { parts: &parts, analyzer }]
                };
                expand(&each)
            }
            QueryKind::Fuzzy { term, max_dist, .. } => {
                let (word, max_dist) = (&*lowercase(term), *max_dist);
                expand(&[Pattern::Typo { word, max_dist, analyzer }])
            }
        }
    }
}

/// The matching documents in memory: their IDs, or where those are when they are texts.
enum InMemory {
    Numbers(Vec<u64>),
    Texts(Vec<u32>),
}

impl InMemory {
    const fn len(&self) -> usize {
        match self {
            Self::Numbers(ids) => ids.len(),
            Self::Texts(slots) => slots.len(),
        }
    }
}

fn in_memory(
    wanted: &Wanted,
    req: &SearchRequest,
    l0: &L0Memtable,
    clock: &Clock,
    excluded: &[String],
    texts: bool,
) -> InMemory {
    let (mask, weights, filter) = (req.query.field_mask(), req.field_weights, &req.filter);
    let (excluded, order, all) = (L0Exclude::Stems(excluded), SortBy::IdAsc, usize::MAX);
    let with_words = |groups: &[Vec<usize>], stems: &[String]| {
        // Every word weighs the same, as nobody sees the scores.
        let idfs = vec![1.0; stems.len()];
        l0.search_synonym_and(
            clock,
            groups,
            stems,
            Some(&idfs),
            mask,
            filter,
            excluded,
            weights,
            1,
            order,
            all,
            u64::MAX,
            None,
            None,
        )
        .0
    };
    let hits: Vec<L0Hit> = match wanted {
        Wanted::Nothing => Vec::new(),
        Wanted::Planned(plan) => {
            search_memory(l0, clock, plan, filter, excluded, order, all, u64::MAX, None).0
        }
        Wanted::Everything => {
            l0.search_match_all(clock, filter, excluded, order, all, u64::MAX, None).0
        }
        Wanted::Phrase(stems, slop, cjk_cont) => {
            let idfs = vec![1.0; stems.len()];
            l0.search_phrase(
                clock,
                stems,
                *slop,
                cjk_cont,
                mask,
                weights,
                Some(&idfs),
                filter,
                excluded,
                1,
                order,
                all,
                u64::MAX,
                None,
            )
            .0
        }
        Wanted::Words(groups) => {
            let stems = groups.concat();
            let mut places = 0..stems.len();
            let groups: Vec<_> =
                groups.iter().map(|g| places.by_ref().take(g.len()).collect()).collect();
            with_words(&groups, &stems)
        }
        Wanted::Found(found) if found.memory_stems.is_empty() => Vec::new(),
        Wanted::Found(found) => with_words(&found.in_memory, &found.memory_stems),
    };
    if texts {
        InMemory::Texts(hits.iter().map(|h| h.slot).collect())
    } else {
        InMemory::Numbers(hits.iter().map(|h| h.id).collect())
    }
}

/// The live documents of a segment that match.
fn matching_docs(
    wanted: &Wanted,
    req: &SearchRequest,
    clock: &Clock,
    seg_idx: usize,
    seg: &MmapSegment,
    dead: &SegmentTombstones,
    excluded: &[String],
) -> RoaringBitmap {
    // Zonemap: no document of this segment can pass the year filter, so none match here.
    if seg.meta.years_disjoint(req.filter.year_min, req.filter.year_max) {
        return RoaringBitmap::new();
    }
    let ticks = &Ticks::new(clock);
    let open = Cutoff::new(0.0, None, ticks);
    let filter = resolve_filter_cached(seg, &req.filter, ticks);
    let (mut allowed, mut range, mut also_dead) = (None, None, None);
    match &filter {
        None => {}
        Some(CachedFilter::Empty) => return RoaringBitmap::new(),
        Some(CachedFilter::Range(first, last)) => range = Some((*first, *last)),
        Some(CachedFilter::Bitmap(docs)) => allowed = Some(&**docs),
        Some(CachedFilter::Exclude(docs)) => also_dead = Some(dead.with_union_arc(docs)),
    }
    let dead = also_dead.as_ref().unwrap_or(dead);
    let fields = Fields { mask: req.query.field_mask(), weights: req.field_weights };
    let with_words = |groups: &[Vec<ScoredMeta>]| {
        // The rarest group goes first, so the others only look at documents that are still possible.
        let docs_of = |g: &[ScoredMeta]| g.iter().map(|sm| u64::from(sm.meta.df)).sum::<u64>();
        let mut order: Vec<&[ScoredMeta]> = groups.iter().map(Vec::as_slice).collect();
        crate::sort::stable_by(&mut order, |a, b| docs_of(a).cmp(&docs_of(b)));
        let Some((first, others)) = order.split_first() else { return RoaringBitmap::new() };
        let mut docs = docs_with_word(seg, first, fields, allowed, range, ticks);
        if !dead.is_empty() {
            docs -= &*dead.to_roaring();
        }
        for group in others {
            if docs.is_empty() {
                break;
            }
            docs = docs_with_word(seg, group, fields, Some(&docs), None, ticks);
        }
        docs
    };
    let mut docs = match wanted {
        Wanted::Nothing => return RoaringBitmap::new(),
        Wanted::Planned(_) if seg.meta.doc_count == 0 => return RoaringBitmap::new(),
        Wanted::Planned(plan) => {
            let mut docs = None;
            search_segment(
                seg,
                seg_idx,
                plan,
                SortBy::IdAsc,
                allowed,
                range,
                dead,
                1,
                open,
                true,
                Some(&mut docs),
            );
            docs.unwrap_or_default()
        }
        Wanted::Everything => {
            let all = || {
                let end = seg.meta.doc_count;
                doc_range(range.map_or(0..end, |(first, last)| first..(last + 1).min(end)))
            };
            let docs = allowed.cloned().unwrap_or_else(all);
            if dead.is_empty() {
                docs
            } else {
                docs - &*dead.to_roaring()
            }
        }
        Wanted::Words(groups) => {
            let find = |stem: &String| {
                let (tid, meta) = seg.dict().lookup_term(stem)?;
                Some(ScoredMeta::with_global_idf(tid, meta, 1.0))
            };
            let groups: Vec<Vec<ScoredMeta>> =
                groups.iter().map(|g| g.iter().filter_map(find).collect()).collect();
            with_words(&groups)
        }
        Wanted::Found(found) => with_words(&found.segments[seg_idx]),
        Wanted::Phrase(stems, slop, cjk_cont) => {
            let mut docs = None;
            search_l1_phrase_scored(
                seg,
                BitPacker4x::new(),
                stems,
                None,
                *slop,
                cjk_cont,
                fields.mask,
                fields.weights,
                SortBy::Relevance,
                None,
                allowed,
                range,
                dead,
                1,
                open,
                true,
                Some(&mut docs),
            );
            docs.unwrap_or_default()
        }
    };
    if !excluded.is_empty() && !docs.is_empty() {
        docs -= build_excluded_bitmap(seg, excluded, Some(&docs), None, ticks);
    }
    docs
}

/// Where a word must be to count.
#[derive(Clone, Copy)]
struct Fields {
    mask: FieldMask,
    /// A document counts when one of its words is in a field that weighs something.
    weights: Option<FieldWeights>,
}

impl Fields {
    /// Whether the word of a list is in the right field of the document that the list is at.
    fn have(
        self,
        seg: &MmapSegment,
        bp: BitPacker4x,
        list: &mut PostingCursor<'_>,
        (block, positions): (&mut DecodedPosBlock, &mut Vec<u32>),
        ticks: &Ticks<'_>,
    ) -> bool {
        // Bit 0: title or code, bit 1: title, bit 2: heading.
        let packed = list.current_packed_tf(bp);
        match (self.mask, self.weights) {
            (FieldMask::All, None) => return true,
            (FieldMask::TitleAndCode, None) => return packed & 1 != 0,
            (FieldMask::Title, None) => return packed & 2 != 0,
            (FieldMask::Heading, None) => return packed & 4 != 0,
            _ => {}
        }
        let counts: [u32; 4] = if packed & 5 == 0 {
            [0, 0, 1, 0]
        } else {
            list.current_positions(bp, &seg.positions, block, positions, ticks);
            count_field_tfs(positions).into()
        };
        let any = |has: &dyn Fn(u32) -> bool| (0..4).any(|f| counts[f as usize] > 0 && has(f));
        any(&|f| self.mask.has(f)) && self.weights.is_none_or(|w| any(&|f| w.has(f)))
    }
}

/// The documents with any of these words in the right field, of those in `allowed` and `range`.
fn docs_with_word(
    seg: &MmapSegment,
    words: &[ScoredMeta],
    fields: Fields,
    allowed: Option<&RoaringBitmap>,
    range: Option<(u32, u32)>,
    ticks: &Ticks<'_>,
) -> RoaringBitmap {
    let bp = BitPacker4x::new();
    let plain = fields.weights.is_none();
    let by_title = plain && fields.mask == FieldMask::Title;
    let postings = if by_title { &seg.title_postings } else { &seg.postings };
    let every = plain && matches!(fields.mask, FieldMask::All | FieldMask::Title);
    let possible = allowed.map_or(u64::MAX, RoaringBitmap::len);
    let bounds = filter_doc_bounds(allowed, range).unwrap_or((0, u32::MAX));
    let expected = words.iter().map(|sm| u64::from(sm.meta.df)).sum();
    let mut docs = DocCollector::new(seg, expected);
    let mut positions = Vec::new();
    for &(mut word) in words {
        if by_title {
            // Words in titles have lists of their own.
            let Some(meta) = seg.resolve_title_meta(word.tid, word.meta) else { continue };
            word = ScoredMeta::with_global_idf(word.tid, meta, 1.0);
        }
        let leap = possible.saturating_mul(LEAP) < u64::from(word.meta.df);
        if every && !leap {
            docs.insert_term(postings, bp, word, allowed, bounds, ticks);
            continue;
        }
        ticks.tick_list(word.meta.df);
        let mut block = DecodedPosBlock::default();
        let mut list = PostingCursor::new(postings, word);
        let mut has = |list: &mut PostingCursor<'_>| {
            every || fields.have(seg, bp, list, (&mut block, &mut positions), ticks)
        };
        if let Some(allowed) = allowed.filter(|_| leap) {
            for doc in allowed {
                ticks.tick(1);
                let at = list.advance_to(bp, doc);
                if list.exhausted {
                    break;
                }
                if at == doc && has(&mut list) {
                    docs.insert(doc);
                }
            }
            continue;
        }
        let mut doc = list.advance_to(bp, bounds.0);
        let mut stop = Ticks::stretch(word.meta.df, doc, bounds.1);
        while !list.exhausted {
            if doc > stop {
                if doc > bounds.1 {
                    break;
                }
                ticks.look();
                stop = Ticks::stretch(word.meta.df, doc, bounds.1);
            }
            if allowed.is_none_or(|a| a.contains(doc)) {
                ticks.tick(1);
                if has(&mut list) {
                    docs.insert(doc);
                }
            }
            doc = list.next_doc(bp);
        }
    }
    let docs = docs.into_bitmap();
    match allowed {
        Some(allowed) => docs & allowed,
        None => docs,
    }
}

/// The matching IDs of a segment or of memory, in rising order.
struct Source {
    /// The next IDs, from `at` on.
    ahead: Vec<u64>,
    at: usize,
    rest: Rest,
}

/// Where the IDs after `ahead` come from.
enum Rest {
    Nothing,
    /// The documents of a segment that are in the order of their IDs.
    InOrder(Arc<MmapSegment>, roaring::bitmap::IntoIter),
    /// Those of any other, from this place in the order of the IDs on.
    ByRank(Arc<MmapSegment>, Words, usize),
}

impl Source {
    fn of(seg: Arc<MmapSegment>, docs: RoaringBitmap) -> Self {
        let (mut ahead, mut rest) = (Vec::new(), Rest::Nothing);
        if seg.docids_monotonic() {
            rest = Rest::InOrder(seg, docs.into_iter());
        } else if docs.len() * FEW < u64::from(seg.meta.doc_count) {
            ahead.extend(docs.iter().map(|d| seg.external_id(d)));
            crate::sort::unstable(&mut ahead);
        } else {
            let docs = Words::of(&docs, seg.meta.doc_count);
            rest = Rest::ByRank(seg, docs, 0);
        }
        Self { ahead, at: 0, rest }
    }

    /// Reads the next block once the last one is used up. Returns the last ID to hand out now, so that there
    /// are `most` at most, or `None` when none follow them.
    fn look_ahead(&mut self, most: usize, block: usize) -> Option<u64> {
        if self.at == self.ahead.len() {
            self.at = 0;
            self.ahead.clear();
            match &mut self.rest {
                Rest::Nothing => {}
                Rest::InOrder(seg, docs) => {
                    let ids = seg.ext_id_decoder();
                    self.ahead.extend(docs.take(block).map(|d| ids.external_id(d)));
                }
                Rest::ByRank(seg, docs, rank) => {
                    let end = seg.meta.doc_count as usize;
                    let by_rank = ByIdRank::new(seg);
                    while *rank < end && self.ahead.len() < block {
                        let doc = by_rank.doc(*rank);
                        *rank += 1;
                        if docs.has(doc) {
                            self.ahead.push(by_rank.id(doc));
                        }
                    }
                }
            }
            if self.ahead.len() < block {
                self.rest = Rest::Nothing;
            }
        }
        let ahead = &self.ahead[self.at..];
        match self.rest {
            _ if ahead.len() > most => Some(ahead[most - 1]),
            Rest::Nothing => None,
            _ => ahead.last().copied(),
        }
    }
}

/// Adds the next IDs of all sources to `out`, in rising order: up to the first ID after which a source
/// has not looked yet.
fn merge_block(sources: &mut Vec<Source>, out: &mut Vec<u64>, block: usize) {
    let start = out.len();
    let share = (BLOCK / sources.len().max(1)).max(64);
    let upto =
        sources.iter_mut().filter_map(|s| s.look_ahead(share, block)).min().unwrap_or(u64::MAX);
    let mut from = 0;
    for source in sources.iter_mut() {
        let next = &source.ahead[source.at..];
        let next = &next[..next.partition_point(|&id| id <= upto)];
        if !next.is_empty() {
            from += 1;
            source.at += next.len();
            out.extend(next);
        }
    }
    if from > 1 {
        crate::sort::unstable(&mut out[start..]);
    }
    sources.retain(|s| s.at < s.ahead.len() || !matches!(s.rest, Rest::Nothing));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::{DocInput, FilterSpec, SearchHit};
    use crate::fields::FieldList;
    use crate::TalonEngine;
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    const WORDS: [&str; 12] = [
        "leave",
        "leaving",
        "policy",
        "policies",
        "nurse",
        "overtime",
        "handbook",
        "remote",
        "ab12",
        "attendance",
        "vacation",
        "holiday",
    ];

    /// The same numbers in every run.
    struct Random(u64);

    impl Random {
        fn below(&mut self, most: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as usize % most
        }

        fn one_in(&mut self, n: usize) -> bool {
            self.below(n) == 0
        }

        fn word(&mut self) -> String {
            // Some words are in most documents and some in few.
            let most = self.below(WORDS.len()) + 1;
            WORDS[self.below(most)].to_owned()
        }

        fn words(&mut self, most: usize) -> Vec<String> {
            (0..=self.below(most)).map(|_| self.word()).collect()
        }

        fn doc(&mut self, id: u64) -> DocInput {
            let (title, code, heading) =
                (self.words(2).join(" "), self.words(1).concat(), self.words(2).join(" "));
            let body =
                (0..=self.below(3)).flat_map(|_| self.words(5)).collect::<Vec<_>>().join(" ");
            let one_of = |n: usize, all: &[&str]| all[n % all.len()].to_owned();
            DocInput {
                id,
                key: format!("key-{id}"),
                title: if self.one_in(4) { String::new() } else { title },
                heading: if self.one_in(2) { String::new() } else { heading },
                code: if self.one_in(2) { String::new() } else { code },
                body,
                tenant_id: self.below(4) as u32,
                status: one_of(self.below(3), &["active", "draft", ""]),
                category: one_of(self.below(2), &["law", "job"]),
                year: 2020 + self.below(5) as u32,
                ..DocInput::default()
            }
        }

        fn mask(&mut self) -> FieldMask {
            use FieldMask::{All, Body, Code, Heading, Title, TitleAndCode};
            [All, All, All, Title, Heading, Code, Body, TitleAndCode][self.below(8)]
        }

        fn query(&mut self) -> QueryKind {
            if self.one_in(4) {
                let mut some = |most| (0..self.below(most)).map(|_| self.query()).collect();
                let (any, none, prefer) = (some(3), some(2), some(2));
                let all = vec![self.query()];
                return QueryKind::Combined { all, any, none, prefer, highlight: false };
            }
            let (field_mask, highlight, require_all) = (self.mask(), false, self.one_in(2));
            let word = self.word();
            let start = self.below(3);
            let part = word[start..(start + 1 + self.below(3)).min(word.len())].to_owned();
            match self.below(8) {
                0 => QueryKind::MatchAll,
                1 => QueryKind::Phrase {
                    terms: self.words(2),
                    cjk_cont: Vec::new(),
                    open_start: self.one_in(3),
                    open_end: self.one_in(3),
                    slop: self.below(3) as u32,
                    field_mask,
                    highlight,
                },
                2 => {
                    let prefix = word[..=self.below(4)].to_owned();
                    QueryKind::Prefix { prefix, field_mask, highlight, prefer_exact: false }
                }
                3 => QueryKind::Infix { needle: part, field_mask, highlight },
                4 => {
                    let needles = [part, self.word()[1..4].to_owned(), "a".repeat(self.below(3))];
                    let needles = needles[..=self.below(3)].to_vec();
                    QueryKind::InfixTerms { needles, require_all, field_mask, highlight }
                }
                5 => {
                    let max_dist = self.below(3) as u8;
                    let term = word.replacen('a', "", 1);
                    QueryKind::Fuzzy { term, max_dist, field_mask, highlight }
                }
                _ => {
                    let mut terms = self.words(3);
                    if self.one_in(6) {
                        terms.push("atendance".to_owned());
                    }
                    QueryKind::Terms { terms, require_all, field_mask, highlight }
                }
            }
        }

        fn request(&mut self) -> SearchRequest {
            let text = |t: &str| t.to_owned();
            let filter = match self.below(8) {
                0 => FilterSpec { tenant_id: Some(self.below(5) as u32), ..Default::default() },
                1 => FilterSpec { tenant_ids: Some(vec![0, 3]), ..Default::default() },
                2 => {
                    FilterSpec { year_min: Some(2021), year_max: Some(2023), ..Default::default() }
                }
                3 => {
                    FilterSpec { exclude_statuses: Some(vec![text("draft")]), ..Default::default() }
                }
                4 => FilterSpec {
                    tenant_id: Some(1),
                    category: Some(text("law")),
                    status: Some(text("")),
                    ..Default::default()
                },
                5 => FilterSpec { statuses: Some(Vec::new()), ..Default::default() },
                _ => FilterSpec::default(),
            };
            let mut weight = || [0.0, 0.0, 1.0, 2.5][self.below(4)];
            let weights =
                FieldWeights { title: weight(), code: weight(), body: weight(), heading: weight() };
            SearchRequest {
                query: self.query(),
                filter,
                exclude_terms: if self.one_in(4) { self.words(1) } else { Vec::new() },
                field_weights: self.one_in(4).then_some(weights),
                allow_typos: self.one_in(2),
                ..SearchRequest::default()
            }
        }
    }

    /// Several segments, two with their IDs out of order, replaced and deleted documents, and documents
    /// in memory.
    fn engine(name: &str, schema: IndexSchema) -> (PathBuf, TalonEngine) {
        let dir = std::env::temp_dir().join(format!("talon_ids_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let eng = TalonEngine::open_or_create(&dir, schema).unwrap();
        let id_key = eng.mapper().id_key();
        let mut random = Random(77);
        let mut doc_of = |i: u64| {
            let mut doc = random.doc(i);
            if let Some(key) = id_key {
                doc.id = key.number_of(&doc.key);
            }
            doc
        };
        for part in 0..5 {
            let ids = (0..1_500 - part * 250).map(|i| i * 5 + part);
            eng.upsert_batch_live(ids.map(&mut doc_of).collect()).unwrap();
            eng.flush_l0(1).unwrap();
        }
        eng.upsert_batch_live((0..700).map(|i| doc_of(i * 13)).collect()).unwrap();
        let deleted: Vec<u64> = (0..400)
            .map(|i| {
                let n = i * 17 + 1;
                id_key.map_or(n, |key| key.number_of(&format!("key-{n}")))
            })
            .collect();
        eng.delete_batch_live(&deleted).unwrap();
        (dir, eng)
    }

    fn all_pages(eng: &TalonEngine, req: &SearchRequest) -> Vec<u64> {
        let (hits, mut more) = eng.first_hits(req.clone(), None).unwrap();
        let ids = |hits: Vec<SearchHit>| hits.into_iter().map(|h| h.id);
        let mut found: Vec<u64> = ids(hits).collect();
        while let Some(pages) = more {
            let (hits, after) = eng.next_hits(pages).unwrap();
            found.extend(ids(hits));
            more = after;
        }
        found.sort_unstable();
        found
    }

    fn numbers(mut found: MatchingIds) -> Vec<u64> {
        let mut ids = Vec::new();
        while found.left() > 0 {
            found.read_numbers(&mut ids);
        }
        ids
    }

    fn text_ids() -> IndexSchema {
        let fields = [("id", "text_id"), ("title", "title"), ("body", "text")];
        IndexSchema { fields: FieldList::new(fields).unwrap(), ..IndexSchema::default() }
    }

    #[test]
    fn they_are_those_of_all_pages_of_the_search() {
        let synonyms = vec![vec!["leave".to_owned(), "vacation".to_owned(), "holiday".to_owned()]];
        for (name, synonyms) in [("plain", Vec::new()), ("synonyms", synonyms)] {
            let (dir, eng) =
                engine(name, IndexSchema { synonyms: synonyms.into(), ..IndexSchema::default() });
            let mut random = Random(5);
            let (mut some, mut forgiven) = (0, 0);
            for round in 0..3 {
                for _ in 0..350 {
                    let req = random.request();
                    let found = eng.search_ids(&req, None).unwrap();
                    let (total, words) = (found.total(), found.similar.clone());
                    let ids = numbers(found);
                    let whole = SearchRequest { limit: usize::MAX, ..req.clone() };
                    let resp = eng.search_unclamped(&whole).unwrap();
                    let mut want: Vec<u64> = resp.hits.iter().map(|h| h.id).collect();
                    want.sort_unstable();
                    assert_eq!(ids, want, "{req:?}");
                    assert_eq!((total, &words), (ids.len() as u64, &resp.similar_words), "{req:?}");
                    if resp.similar_words.is_empty() {
                        assert_eq!(ids, all_pages(&eng, &req), "{req:?}");
                    }
                    some += usize::from(!ids.is_empty());
                    forgiven += usize::from(!resp.similar_words.is_empty());
                    let limit = random.below(6_000) as u64;
                    let limited = eng.search_ids(&req, Some(limit)).unwrap();
                    assert_eq!(limited.total(), total);
                    assert_eq!(numbers(limited), ids[..ids.len().min(limit as usize)]);
                }
                // Then with nothing in memory, and with one segment.
                if round == 0 {
                    eng.flush_l0(1).unwrap();
                } else {
                    eng.compact(1).unwrap();
                }
            }
            assert!(some > 600 && forgiven > 5, "{some} {forgiven}");
            drop(eng);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn text_ids_are_those_of_the_search() {
        let schema = text_ids();
        let (dir, eng) = engine("texts", schema);
        let mut random = Random(9);
        for _ in 0..150 {
            let req = random.request();
            let whole = SearchRequest { limit: usize::MAX, ..req.clone() };
            let want: BTreeSet<String> = eng
                .search_unclamped(&whole)
                .unwrap()
                .hits
                .into_iter()
                .filter_map(|h| h.key)
                .collect();
            let mut found = eng.search_ids(&req, None).unwrap();
            assert_eq!(found.total(), want.len() as u64);
            let mut ids = Vec::new();
            while found.left() > 0 {
                found.read_texts(&mut ids).unwrap();
            }
            assert_eq!(ids.len(), want.len());
            assert_eq!(ids.into_iter().collect::<BTreeSet<_>>(), want, "{req:?}");
            let mut few = Vec::new();
            let mut limited = eng.search_ids(&req, Some(1_100)).unwrap();
            while limited.left() > 0 {
                limited.read_texts(&mut few).unwrap();
            }
            assert_eq!(few.len(), want.len().min(1_100));
        }
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_and_the_packed_form_have_the_whole_answer() {
        let (dir, eng) = engine("forms", IndexSchema::default());
        for (q, limit) in [("leave", None), ("*", None), ("*", Some(0)), ("nothing", None)] {
            let find = || eng.search_ids(&crate::parser::parse_query(q, 20), limit).unwrap();
            let (total, want) = (find().total(), numbers(find()));
            let (mut found, mut json) = (find(), Vec::new());
            while found.write_json(&mut json, 64 * 1024).unwrap() {}
            let read: serde_json::Value = serde_json::from_slice(&json).unwrap();
            assert_eq!(read, serde_json::json!({ "total_hits": total, "ids": want }));
            let packed = find().into_packed().unwrap();
            let (head, ids) = packed[1..].split_at(packed[0] as usize / 8);
            assert_eq!(ids, want);
            let head: Vec<u8> = head.iter().flat_map(|w| w.to_le_bytes()).collect();
            let head: serde_json::Value = serde_json::from_slice(&head).unwrap();
            assert_eq!(head, serde_json::json!({ "total_hits": total }));
        }
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Another thread moves a customer between two states, in batches so large that a search can meet
    /// one half written.
    #[test]
    fn an_answer_is_of_one_state_while_another_thread_writes() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (dir, eng) = engine("thread", IndexSchema::default());
        let all = |word: &str| -> Vec<DocInput> {
            let doc =
                |id| DocInput { id, title: word.to_owned(), tenant_id: 50, ..Default::default() };
            (0..3_000).map(|i| doc(i * 2)).collect()
        };
        let gone: Vec<u64> = (0..3_000).step_by(3).map(|i| i * 2).collect();
        eng.upsert_batch_live(all("yes")).unwrap();
        let (done, flushes) = (AtomicBool::new(false), 40);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                for n in (0..).take_while(|_| !done.load(Ordering::Relaxed)) {
                    eng.upsert_batch_live(all(["no", "yes"][n % 2])).unwrap();
                    eng.delete_batch_live(&gone).unwrap();
                    if n % flushes == 0 {
                        eng.flush_l0(1).unwrap();
                    }
                }
            });
            let check = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let filter = FilterSpec { tenant_id: Some(50), ..FilterSpec::default() };
                let mut seen = BTreeSet::new();
                for n in 0..600 {
                    let q = ["yes", "yes*", "*", "no yes"][n % 4];
                    let req = SearchRequest {
                        filter: filter.clone(),
                        ..crate::parser::parse_query(q, 20)
                    };
                    let count = numbers(eng.search_ids(&req, None).unwrap()).len();
                    assert!([0, 2_000, 3_000].contains(&count), "{q}: {count}");
                    assert!(n % 4 < 2 || count > 0, "{q}: {count}");
                    seen.insert(count);
                }
                assert!(seen.len() > 1, "{seen:?}");
            }));
            done.store(true, Ordering::Relaxed);
            check.unwrap();
        });
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Those of the documents in memory, that is. Many answers can be under way for long.
    #[test]
    fn text_ids_are_not_copied_before_they_are_read() {
        let schema = text_ids();
        let (dir, eng) = engine("not_copied", schema);
        let shares = || Arc::strong_count(&eng.snap.load().l0);
        let (before, req) = (shares(), crate::parser::parse_query("*", 20));
        let mut found = eng.search_ids(&req, None).unwrap();
        assert_eq!(shares(), before + 1, "it reads them from the index");
        let counted = eng.search_ids(&req, Some(0)).unwrap();
        assert_eq!((counted.total(), shares()), (found.total(), before + 1), "counting needs none");
        // They come first, so that the memory is not kept for the others.
        let (memory, mut ids) = (eng.l0_len(), Vec::new());
        while ids.len() < memory {
            found.read_texts(&mut ids).unwrap();
        }
        assert_eq!((ids.len(), shares()), (memory, before));
        assert!(found.left() > 0);
        drop((found, eng));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn numbers_that_did_not_fit_are_still_to_be_read() {
        let (dir, eng) = engine("did_not_fit", IndexSchema::default());
        let find = || eng.search_ids(&crate::parser::parse_query("*", 20), Some(2)).unwrap();
        let want = numbers(find());
        for how in 0..3 {
            let (mut found, mut out) = (find(), Vec::new());
            assert!(found.write_packed(&mut out, 8));
            assert_eq!((found.left(), &*out), (1, &want[0].to_le_bytes()[..]));
            let rest = match how {
                0 => numbers(found),
                1 => found.into_packed().unwrap().split_off(1 + 24 / 8),
                _ => {
                    assert!(!found.write_packed(&mut out, 16));
                    assert_eq!(found.left(), 0);
                    vec![u64::from_le_bytes(out[8..].try_into().unwrap())]
                }
            };
            assert_eq!(rest, want[1..], "{how}");
        }
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scored_numbers_that_did_not_fit_are_still_to_be_read() {
        let (dir, eng) = engine("scored_did_not_fit", IndexSchema::default());
        let find =
            || eng.search_ids_scored(&crate::parser::parse_query(WORDS[0], 20), Some(2)).unwrap();
        let want = numbers(find());
        assert_eq!(want.len(), 2);
        for how in 0..3 {
            let (mut found, mut out) = (find(), Vec::new());
            assert!(found.write_packed(&mut out, 8));
            assert_eq!((found.left(), &*out), (1, &want[0].to_le_bytes()[..]));
            let rest = match how {
                0 => numbers(found),
                1 => {
                    let packed = found.into_packed().unwrap();
                    let head_len = usize::try_from(packed[0].to_le()).unwrap();
                    let head_words = 1 + head_len / 8;
                    let head_bytes: Vec<u8> =
                        packed[1..head_words].iter().flat_map(|w| w.to_ne_bytes()).collect();
                    let head: serde_json::Value =
                        serde_json::from_slice(&head_bytes[..head_len]).unwrap();
                    assert_eq!(
                        head["scores"].as_array().unwrap().len(),
                        1,
                        "packed_head must align scores with remaining unread IDs"
                    );
                    packed[head_words..].to_vec()
                }
                _ => {
                    assert!(!found.write_packed(&mut out, 16));
                    assert_eq!(found.left(), 0);
                    vec![u64::from_le_bytes(out[8..].try_into().unwrap())]
                }
            };
            assert_eq!(rest, want[1..], "{how}");
        }
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_whole_answer_with_text_ids_has_the_time_of_the_search() {
        use std::sync::atomic::Ordering::Relaxed;
        let (dir, eng) = engine("whole_in_time", text_ids());
        let find = |looks| {
            let mut req = crate::parser::parse_query("*", 20);
            let (deadline, counted) = crate::clock::Deadline::at_look(looks);
            req.deadline = Some(deadline);
            eng.search_ids(&req, None).map(|found| (found, counted))
        };
        let (found, counted) = find(u64::MAX).unwrap();
        let until_found = counted.count.load(Relaxed);
        let whole = found.into_packed().unwrap();
        let looks = counted.count.load(Relaxed);
        assert!(looks > until_found + 2, "{until_found} and {looks}");
        for at in [until_found, looks - 1] {
            let err = find(at).unwrap().0.into_packed().unwrap_err();
            assert!(crate::is_search_timeout(&err), "{err}");
        }
        assert_eq!(find(looks).unwrap().0.into_packed().unwrap(), whole);
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn so_many_ids_can_have_scores() {
        let dir = std::env::temp_dir().join(format!("talon_most_scores_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let eng = TalonEngine::open_or_create(&dir, IndexSchema::default()).unwrap();
        let most = MOST_SCORES as u64;
        let doc = |id| DocInput { id, title: "red tea mug".into(), ..DocInput::default() };
        eng.upsert_batch_live((1..=most).map(doc).collect()).unwrap();
        let req = crate::parser::parse_query("mug", 20);
        assert_eq!(eng.search_ids_scored(&req, None).unwrap().left(), most);
        // One too many, and none of them is kept to find that out.
        eng.upsert_batch_live(vec![doc(most + 1)]).unwrap();
        crate::memtable::reset_l0_high_water();
        assert!(eng.search_ids_scored(&req, None).is_err());
        let (_, kept) = crate::memtable::l0_high_water();
        assert!(kept <= 64, "{kept}");
        eng.delete_batch_live(&[most + 1]).unwrap();
        eng.flush_l0(1).unwrap();
        eng.upsert_batch_live(vec![doc(most + 1)]).unwrap();
        for limit in [None, Some(most + 1)] {
            let err = eng.search_ids_scored(&req, limit).unwrap_err();
            assert!(crate::is_search_too_large(&err), "{err}");
        }
        // Nor for the bonus of words that are near each other.
        for words in ["tea mug", "red tea mug"] {
            let mut req = crate::parser::parse_query(words, 20);
            for weights in [None, Some(crate::FieldWeights { title: 2.0, ..Default::default() })] {
                req.field_weights = weights;
                crate::query::scorers::reset_prox_high_water();
                crate::memtable::reset_l0_high_water();
                let err = eng.search_ids_scored(&req, None).unwrap_err();
                assert!(crate::is_search_too_large(&err), "{err}");
                let kept =
                    (crate::query::scorers::prox_high_water(), crate::memtable::l0_high_water().1);
                assert!(kept.0 == 0 && kept.1 <= 64, "{words}: {kept:?}");
            }
        }
        let found = eng.search_ids_scored(&req, Some(most)).unwrap();
        assert_eq!((found.left(), found.total()), (most, most + 1));
        assert_eq!(eng.search_ids(&req, None).unwrap().left(), most + 1);
        // A replaced and a deleted document do not count.
        eng.upsert_batch_live(vec![doc(1)]).unwrap();
        eng.delete_batch_live(&[2]).unwrap();
        let found = eng.search_ids_scored(&req, None).unwrap();
        assert_eq!((found.left(), found.total()), (most, most));
        drop((found, eng));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scored_text_ids_hydrate_lazily_and_share_clock() {
        use std::sync::atomic::Ordering::Relaxed;
        let schema = text_ids();
        let (dir, eng) = engine("scored_lazy_clock", schema.clone());
        let req = crate::parser::parse_query(WORDS[0], 20);
        // 1. Lazy batching across > SCORED_TEXT_BATCH matches on a multi-segment + L0 index.
        let found = eng.search_ids_scored(&req, None).unwrap();
        assert!(found.left() as usize > SCORED_TEXT_BATCH);
        if let Ids::ScoredTexts { ref batch, loc_at, .. } = found.ids {
            assert!(batch.is_empty() && loc_at == 0, "find_scored must not eagerly hydrate keys");
        } else {
            panic!("expected ScoredTexts");
        }
        drop(found);

        // Streaming across small JSON pieces emits every key and matching score in rank order,
        // and a pause of the consumer between batches costs none of `search_timeout_ms`.
        let mut paused_req = req.clone();
        paused_req.search_timeout_ms = Some(600_000);
        let mut stream = eng.search_ids_scored(&paused_req, None).unwrap();
        let mut batch1 = Vec::new();
        stream.read_texts(&mut batch1).unwrap();
        assert_eq!(batch1.len(), SCORED_TEXT_BATCH);
        let remaining = |stream: &MatchingIds| match &stream.ids {
            Ids::ScoredTexts { budget, .. } => budget.remaining().unwrap(),
            _ => panic!("expected ScoredTexts"),
        };
        let before = remaining(&stream);
        std::thread::sleep(std::time::Duration::from_millis(60));
        let mut all_ids = batch1;
        // Compared with the time of the read alone, so that the speed of the machine does not matter.
        let reading = std::time::Instant::now();
        stream.read_texts(&mut all_ids).unwrap();
        let read = reading.elapsed();
        assert!(remaining(&stream) + read >= before, "the pause was counted");
        while stream.left() > 0 {
            stream.read_texts(&mut all_ids).unwrap();
        }
        assert_eq!(all_ids.len() as u64, stream.total());

        let mut stream = eng.search_ids_scored(&req, None).unwrap();
        let mut full = Vec::new();
        loop {
            let mut piece = Vec::new();
            let more = stream.write_json(&mut piece, 64).unwrap();
            full.extend_from_slice(&piece);
            if !more {
                break;
            }
        }
        let parsed: serde_json::Value = serde_json::from_slice(&full).unwrap();
        let ids = parsed["ids"].as_array().unwrap();
        let scores = parsed["scores"].as_array().unwrap();
        assert_eq!(ids.len(), scores.len());
        assert_eq!(ids.len() as u64, stream.total());
        assert_eq!(stream.left(), 0);
        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);

        // 2. Deterministic single-segment check that ranking and batch hydration share one Clock.
        let dir_one =
            std::env::temp_dir().join(format!("talon_ids_scored_clock_one_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_one);
        let eng_one = TalonEngine::open_or_create(&dir_one, schema).unwrap();
        let id_key = eng_one.mapper().id_key().unwrap();
        let docs: Vec<DocInput> = (0..100u64)
            .map(|i| {
                let key = format!("doc-{i}");
                DocInput {
                    id: id_key.number_of(&key),
                    key,
                    title: format!("{} item {i}", WORDS[0]),
                    body: format!("{} body {i}", WORDS[0]),
                    ..DocInput::default()
                }
            })
            .collect();
        eng_one.upsert_batch_live(docs).unwrap();
        eng_one.flush_l0(1).unwrap();

        let (probe_deadline, probe_looks) = crate::clock::Deadline::at_look(u64::MAX);
        let mut probe_req = req.clone();
        probe_req.deadline = Some(probe_deadline);
        let found_one = eng_one.search_ids_scored(&probe_req, None).unwrap();
        let rank_looks = probe_looks.count.load(Relaxed);
        assert!(rank_looks > 0 && found_one.left() == 100);
        drop(found_one);

        // With budget equal to rank_looks, ranking finishes and the very first batch hydration
        // look trips the shared deadline (never resetting a fresh clock).
        let (tight_deadline, _) = crate::clock::Deadline::at_look(rank_looks);
        let mut tight_req = req;
        tight_req.deadline = Some(tight_deadline);
        let mut timed = eng_one.search_ids_scored(&tight_req, None).unwrap();
        let err = timed.read_texts(&mut Vec::new()).unwrap_err();
        assert!(crate::is_search_timeout(&err), "expected timeout, got {err}");

        // Expiring one look earlier stops synchronous scored preparation before returning Ok.
        let (early_deadline, _) = crate::clock::Deadline::at_look(rank_looks - 1);
        let mut early_req = crate::parser::parse_query(WORDS[0], 20);
        early_req.deadline = Some(early_deadline);
        let err = eng_one.search_ids_scored(&early_req, None).unwrap_err();
        assert!(crate::is_search_timeout(&err), "expected prep timeout, got {err}");
        drop(eng_one);
        let _ = std::fs::remove_dir_all(&dir_one);
    }

    #[test]
    fn scored_ids_single_segment_sort_checks_clock_before_result_copying() {
        use std::sync::atomic::Ordering::Relaxed;

        let dir =
            std::env::temp_dir().join(format!("talon_ids_scored_sort_clk_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let eng = TalonEngine::open_or_create(&dir, IndexSchema::default()).unwrap();
        let docs: Vec<DocInput> = (1..=256u64)
            .map(|id| DocInput {
                id,
                title: format!("{} item {id}", WORDS[0]),
                body: format!("{} {}", WORDS[0], WORDS[(id as usize) % WORDS.len()]),
                ..DocInput::default()
            })
            .collect();
        eng.upsert_batch_live(docs).unwrap();

        let base_req = crate::parser::parse_query(WORDS[0], 20);
        for flush in [false, true] {
            if flush {
                eng.flush_l0(1).unwrap();
            }
            // Measure scan-only looks (`limit = Some(1)` keeps 1 doc in `TopK::Few` / `Page`,
            // avoiding the O(N log N) sort and result-copying ticks).
            let (scan_deadline, scan_counter) = crate::clock::Deadline::at_look(u64::MAX);
            let mut scan_req = base_req.clone();
            scan_req.deadline = Some(scan_deadline);
            let one = eng.search_ids_scored(&scan_req, Some(1)).unwrap();
            assert_eq!(one.total(), 256, "flush={flush}");
            let scan_looks = scan_counter.count.load(Relaxed);

            // Measure unlimited scored looks (scan + O(N log N) sort + result copying).
            let (all_deadline, all_counter) = crate::clock::Deadline::at_look(u64::MAX);
            let mut all_req = base_req.clone();
            all_req.deadline = Some(all_deadline);
            let all = eng.search_ids_scored(&all_req, None).unwrap();
            assert_eq!(all.left(), 256, "flush={flush}");
            let all_looks = all_counter.count.load(Relaxed);

            // Result copying for 256 hits contributes at most `1 + 256 / TURNS` (~65) looks,
            // whereas sorting 256 items ticks on every comparison (hundreds of looks).
            let max_copy_looks = (256 / crate::clock::TURNS as u64) + 2;
            assert!(
                all_looks > scan_looks + max_copy_looks * 4,
                "flush={flush}: expected sort to add many clock looks (scan={scan_looks}, all={all_looks})"
            );

            // Expiring well before result copying would begin stops immediately inside the sort.
            let stop_at = scan_looks + 10;
            assert!(stop_at + max_copy_looks < all_looks, "flush={flush}");
            let (sort_deadline, sort_counter) = crate::clock::Deadline::at_look(stop_at);
            let mut sort_req = base_req.clone();
            sort_req.deadline = Some(sort_deadline);
            let err = eng.search_ids_scored(&sort_req, None).unwrap_err();
            assert!(crate::is_search_timeout(&err), "flush={flush}: expected timeout, got {err}");
            assert_eq!(
                sort_counter.count.load(Relaxed),
                stop_at + 1,
                "flush={flush}: sort must stop on the first expired look"
            );
        }

        drop(eng);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

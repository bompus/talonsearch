//! Finds what a combined search matches, `WINDOW` documents at a time.
//!
//! Each part finds its documents of a window among those that are still possible, the rarest
//! required part first, so that phrases read the places of words in few documents. The same walk
//! goes over segments and over the documents in memory.

use super::cursor::InternalHit;
use super::cursor::{push_top_k, Cutoff, PostingCursor, ScoredDoc, ScoredMeta, TopK};
use super::cut_phrase::{CutPhrase, Slot};
use super::documents;
use super::filter::{filter_doc_bounds, select_sorted_docs, DocCollector};
use super::many::Weights;
use super::plan::{Look, Part, Plan, Planner};
use super::scorers::{
    max_prox_weight, ScoreWindow, SlotSet, MAX_BOOSTED_TERMS, PLACES_STEPS, WINDOW, WINDOW_LAST,
    WINDOW_STEPS,
};
use crate::analyzer::Analyzer;
use crate::checked::Checked;
use crate::clock::{Clock, Ticks};
use crate::codec::{bm25f_score_from_qtf, from_whole_score, whole_score, DecodedPosBlock};
use crate::doc::{FieldMask, FieldWeights, FilterSpec, QueryKind, SortBy};
use crate::keyed::{KeyedMap, KeyedSet};
use crate::memtable::{
    best_weighted_proximity_masked, bm25f_weighted_score, count_field_tfs, find_phrase,
    find_phrase_exact_end, has_pair_at_delta, FacetCounter, L0Counts, L0Exclude, L0Hit, L0Memtable,
    L0Part, L0Posting, Page, Wanted,
};
use crate::packing::{BitPacker, BitPacker4x};
use crate::schema::IndexSchema;
use crate::segment::{MmapSegment, SegmentTombstones};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::Cell;
use std::hash::Hash;
use std::ops::ControlFlow;
use std::sync::Arc;

#[cfg(test)]
thread_local! {
    static COMBINED_WINDOWS_VISITED: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_combined_windows_visited() {
    COMBINED_WINDOWS_VISITED.set(0);
}

#[cfg(test)]
pub(crate) fn combined_windows_visited() -> usize {
    COMBINED_WINDOWS_VISITED.get()
}

/// A part with more words than this reads its lists one after the other, a stretch of documents at
/// a time, instead of all of them side by side. Each open list takes 1.3 KB.
const MOST_OPEN: usize = if cfg!(test) { 3 } else { 64 };
/// Documents in a stretch.
pub(super) const STRETCH: u32 = if cfg!(test) { 2 } else { 8 } * WINDOW as u32;
/// Bounds are sums in another order than scores, and either can round. This is more than a sum of
/// 1,024 words can round by.
const SLACK: f64 = 1.000_1;

/// A word in the document that its list is at.
pub(super) trait Word {
    /// How often the word is in the document, packed with whether it is in the title or code.
    fn tf(&mut self) -> u32;
    fn idf(&self) -> f32;
    /// Where the word is in the document.
    fn places(&mut self, out: &mut Vec<u32>, ticks: &Ticks<'_>);
}

/// The documents of a word, in rising order.
pub(super) trait List: Word {
    /// Goes to the first document from `doc` on, only forward. `u32::MAX` at the end.
    fn seek(&mut self, doc: u32) -> u32;
    fn next(&mut self) -> u32;
    /// The highest score of a document in this window, and where the word can be in one: bit 0 for the
    /// title or code, bit 1 for the title.
    fn most(&mut self, base: u32, last: u32) -> (f32, u32);
    /// The highest score of any document.
    fn top(&self) -> f32;
    /// The number of its word among those of `Shared`.
    fn shared(&self) -> Option<usize> {
        None
    }
}

const NO_BOUND: (u32, f32, u32) = (u32::MAX, 0.0, 0);

/// A list of a segment.
struct OnDisk<'a> {
    cursor: PostingCursor<'a>,
    bp: BitPacker4x,
    positions: &'a Checked,
    /// Made when places are read.
    cache: Option<Box<DecodedPosBlock>>,
    /// The window that `most` was asked for last, and its answer. The cursor cannot look back.
    bound: (u32, f32, u32),
    shared: Option<usize>,
}

impl<'a> OnDisk<'a> {
    fn new(seg: &'a MmapSegment, meta: &ScoredMeta, shared: Option<usize>) -> Self {
        Self {
            cursor: PostingCursor::new(&seg.postings, *meta),
            bp: BitPacker4x::new(),
            positions: &seg.positions,
            cache: None,
            bound: NO_BOUND,
            shared,
        }
    }
}

impl Word for OnDisk<'_> {
    #[inline]
    fn tf(&mut self) -> u32 {
        self.cursor.current_packed_tf(self.bp)
    }

    #[inline]
    fn idf(&self) -> f32 {
        self.cursor.term_idf
    }

    fn places(&mut self, out: &mut Vec<u32>, ticks: &Ticks<'_>) {
        let cache = self.cache.get_or_insert_default();
        self.cursor.current_positions(self.bp, self.positions, cache, out, ticks);
    }
}

impl List for OnDisk<'_> {
    #[inline]
    fn seek(&mut self, doc: u32) -> u32 {
        self.cursor.advance_to(self.bp, doc)
    }

    #[inline]
    fn next(&mut self) -> u32 {
        self.cursor.next_doc(self.bp)
    }

    fn most(&mut self, base: u32, last: u32) -> (f32, u32) {
        if self.bound.0 == base {
            return (self.bound.1, self.bound.2);
        }
        let (mut most, mut fields, mut at) = (0.0f32, 0, base);
        while at <= last {
            let (score, end) = self.cursor.shallow_seek_block_max(at);
            most = most.max(score);
            if score > 0.0 {
                let block = self.cursor.shallow_block(at);
                fields |= u32::from(block.has_heading()) << 2
                    | u32::from(block.has_title()) << 1
                    | u32::from(block.has_title_code());
            }
            if end == u32::MAX || (fields == 7 && most >= self.cursor.term_max_score) {
                break;
            }
            at = end + 1;
        }
        self.bound = (base, most, fields);
        (most, fields)
    }

    fn top(&self) -> f32 {
        self.cursor.term_max_score
    }

    fn shared(&self) -> Option<usize> {
        self.shared
    }
}

/// A word that only one document has.
struct Once<'a>(&'a ScoredMeta);

impl Word for Once<'_> {
    fn tf(&mut self) -> u32 {
        self.0.meta.pulsed_tf()
    }

    fn idf(&self) -> f32 {
        self.0.term_idf
    }

    fn places(&mut self, out: &mut Vec<u32>, _: &Ticks<'_>) {
        out.clear();
        out.push(self.0.meta.pulsed_pos());
    }
}

/// A list of the documents in memory.
#[derive(Clone)]
struct InMemory<'a> {
    part: &'a L0Part<'a>,
    rest: &'a [L0Posting],
    idf: f32,
}

impl InMemory<'_> {
    #[inline]
    fn doc(&self) -> u32 {
        self.rest.first().map_or(u32::MAX, |p| p.local_idx())
    }
}

impl Word for InMemory<'_> {
    #[inline]
    fn tf(&mut self) -> u32 {
        self.rest[0].packed_tf()
    }

    #[inline]
    fn idf(&self) -> f32 {
        self.idf
    }

    fn places(&mut self, out: &mut Vec<u32>, ticks: &Ticks<'_>) {
        out.clear();
        out.extend_from_slice(self.part.places_of(&self.rest[0], ticks));
    }
}

impl List for InMemory<'_> {
    #[inline]
    fn seek(&mut self, doc: u32) -> u32 {
        // The next one is near for most.
        let mut step = 1;
        while self.rest.get(step).is_some_and(|p| p.local_idx() < doc) {
            step *= 2;
        }
        let near = &self.rest[..self.rest.len().min(step + 1)];
        self.rest = &self.rest[near.partition_point(|p| p.local_idx() < doc)..];
        self.doc()
    }

    #[inline]
    fn next(&mut self) -> u32 {
        self.rest = self.rest.get(1..).unwrap_or_default();
        self.doc()
    }

    fn most(&mut self, _base: u32, _last: u32) -> (f32, u32) {
        (f32::INFINITY, 7)
    }

    fn top(&self) -> f32 {
        f32::INFINITY
    }
}

/// Which places of a word count, and how much.
#[derive(Clone, Copy)]
pub(super) struct Weigh {
    fields: FieldMask,
    pub(super) weights: Option<FieldWeights>,
    scored: bool,
}

impl Weigh {
    /// The score of a word in the document of its list, unless it is in no field that counts.
    #[inline]
    fn word(self, list: &mut impl Word, places: &mut Vec<u32>, ticks: &Ticks<'_>) -> Option<f32> {
        let tf = list.tf();
        let maybe = match self.fields {
            FieldMask::All | FieldMask::Body => true,
            FieldMask::TitleAndCode | FieldMask::Code => tf & 1 != 0,
            FieldMask::Title => tf & 2 != 0,
            FieldMask::Heading => tf & 4 != 0,
        };
        if !maybe {
            return None;
        }
        if let Some(weights) = self.weights {
            list.places(places, ticks);
            let (title, code, body, heading) = count_field_tfs(places);
            let found = places.iter().any(|&p| self.fields.has(p));
            let score = bm25f_weighted_score(list.idf(), title, code, body, heading, weights);
            return (found && score > 0.0).then_some(score);
        }
        let look = match self.fields {
            FieldMask::Code => true,
            // Without title, code or heading, only the body is left.
            FieldMask::Body => tf & 5 != 0,
            _ => false,
        };
        if look {
            list.places(places, ticks);
            if !places.iter().any(|&p| self.fields.has(p)) {
                return None;
            }
        }
        Some(if self.scored { bm25f_score_from_qtf(list.idf(), tf) } else { 0.0 })
    }

    #[inline]
    pub(super) fn has(self, place: u32) -> bool {
        self.fields.has(place) && self.weights.is_none_or(|w| w.has(place))
    }

    fn all_places(self) -> bool {
        self.fields == FieldMask::All && self.weights.is_none()
    }
}

/// The matches of a part with very many words, a stretch of documents at a time.
struct Stretches<'a> {
    bp: BitPacker4x,
    metas: &'a [ScoredMeta],
    postings: &'a Checked,
    positions: &'a Checked,
    /// For each word its first document after the stretch, and the first of them all.
    next: Vec<u32>,
    later: u32,
    best: bool,
    /// The highest score of any document.
    top: f64,
    /// The first document of the stretch, `u32::MAX` before the first.
    start: u32,
    seen: Vec<u64>,
    scores: Vec<f32>,
}

impl Stretches<'_> {
    fn read(&mut self, doc: u32, weigh: Weigh, places: &mut Vec<u32>, ticks: &Ticks<'_>) {
        let start = doc / STRETCH * STRETCH;
        if start == self.start {
            return;
        }
        self.start = start;
        // Made when a document is asked for: many parts are never read in a segment.
        self.seen.clear();
        self.seen.resize(STRETCH as usize / 64, 0);
        self.scores.clear();
        self.scores.resize(STRETCH as usize, 0.0);
        let end = start + STRETCH;
        let (seen, scores, best) = (&mut self.seen, &mut self.scores, self.best);
        let mut give = |slot: usize, score: f32| {
            seen[slot / 64] |= 1 << (slot % 64);
            let sum = &mut scores[slot];
            *sum = if best { sum.max(score) } else { *sum + score };
        };
        let mut cache = None;
        for (meta, next) in self.metas.iter().zip(&mut self.next) {
            ticks.tick(1);
            if *next >= end {
                continue;
            }
            if meta.meta.is_pulsed() {
                // It is before `start` when nothing asked for the stretch that has it.
                if let Some(slot) = next.checked_sub(start) {
                    if let Some(score) = weigh.word(&mut Once(meta), places, ticks) {
                        give(slot as usize, score);
                    }
                }
                *next = u32::MAX;
                continue;
            }
            let cursor = PostingCursor::new(self.postings, *meta);
            let (bp, positions) = (self.bp, self.positions);
            let mut list = OnDisk {
                cursor,
                bp,
                positions,
                cache: cache.take(),
                bound: NO_BOUND,
                shared: None,
            };
            let mut doc = list.seek(start.max(*next));
            while doc < end {
                if weigh.weights.is_some() {
                    ticks.tick(PLACES_STEPS);
                }
                if let Some(score) = weigh.word(&mut list, places, ticks) {
                    give((doc - start) as usize, score);
                }
                doc = list.next();
            }
            *next = doc;
            cache = list.cache;
        }
        self.later = self.next.iter().copied().min().unwrap_or(u32::MAX);
    }

    /// No document before this one, from `from` on, matches.
    fn next_doc(&self, from: u32) -> u32 {
        if self.start == u32::MAX || from < self.start || from >= self.start + STRETCH {
            return from.max(self.later);
        }
        let slot = (from - self.start) as usize;
        let mut mask = u64::MAX << (slot % 64);
        for (i, word) in self.seen.iter().enumerate().skip(slot / 64) {
            if word & mask != 0 {
                return self.start + i as u32 * 64 + (word & mask).trailing_zeros();
            }
            mask = u64::MAX;
        }
        self.later
    }
}

/// The bonus for words close together, as in `scorers::Bonus`.
struct Near<L> {
    unit: f32,
    /// The lists of the words once more, to read places in the few documents that have all.
    lists: Vec<L>,
}

/// What is read of a part in one segment, or in one table in memory.
enum Lists<'a, L> {
    Open {
        lists: Vec<L>,
        best: bool,
        near: Option<Near<L>>,
    },
    Stretches(Stretches<'a>),
    Cut(CutPhrase<'a, L>),
    /// Every word must be there. `order` has the rarest first, and a word of a phrase that is there twice
    /// only once. `same` has for each word the one that is read for it.
    Every {
        lists: Vec<L>,
        order: Vec<usize>,
        same: Vec<usize>,
        slop: Option<u32>,
        cjk_cont: &'a [bool],
        prefer_exact_end: bool,
        // Keep the original window bound and count every match for a cut phrase.
        cut_top: Option<f64>,
        near: Option<f32>,
        places: Vec<Vec<u32>>,
    },
}

enum Node<'a, L> {
    Part {
        lists: Lists<'a, L>,
        weigh: Weigh,
    },
    Everything,
    Nothing,
    Group {
        all: Vec<Node<'a, L>>,
        any: Vec<Node<'a, L>>,
        none: Vec<Node<'a, L>>,
        prefer: Vec<Node<'a, L>>,
    },
}

/// A node and about how many entries of lists it reads.
type Opened<'a, L> = (Node<'a, L>, u64);

/// Opens the lists of a plan. `open` gives those of one part, and `can` says which plans can match at all,
/// as no list is opened for the others.
fn open_plan<'a, L>(
    plan: &'a Plan,
    can: &impl Fn(&Plan) -> bool,
    open: &mut impl FnMut(&'a Part) -> Opened<'a, L>,
) -> Opened<'a, L> {
    if !can(plan) {
        return (Node::Nothing, 0);
    }
    let Plan::Group { all, any, none, prefer } = plan else {
        return match plan {
            Plan::Part(part) => open(part),
            Plan::Everything => (Node::Everything, u64::MAX),
            _ => (Node::Nothing, 0),
        };
    };
    let many = |list: &'a [Plan], open: &mut _| {
        let mut out: Vec<Opened<'a, L>> = list.iter().map(|p| open_plan(p, can, open)).collect();
        let nothing = out.iter().any(|n| matches!(n.0, Node::Nothing));
        out.retain(|n| !matches!(n.0, Node::Nothing));
        crate::sort::stable_by(&mut out, |a, b| a.1.cmp(&b.1));
        let cost = out.iter().fold(0u64, |sum, n| sum.saturating_add(n.1));
        let least = out.first().map_or(0, |n| n.1);
        (out.into_iter().map(|n| n.0).collect::<Vec<_>>(), nothing, least, cost)
    };
    let (mut required, nothing, least, _) = many(all, open);
    if nothing {
        return (Node::Nothing, 0);
    }
    let (mut choice, _, _, sum) = many(any, open);
    if choice.is_empty() && !any.is_empty() {
        return (Node::Nothing, 0);
    }
    let mut cost = if all.is_empty() { sum } else { least };
    if !required.is_empty() && !choice.is_empty() {
        let any = std::mem::take(&mut choice);
        let choice = Node::Group { all: Vec::new(), any, none: Vec::new(), prefer: Vec::new() };
        let at = if sum < least { 0 } else { required.len() };
        required.insert(at, choice);
        cost = cost.min(sum);
    }
    let (none, prefer) = (many(none, open).0, many(prefer, open).0);
    (Node::Group { all: required, any: choice, none, prefer }, cost)
}

/// The matches of a node in one window. A sum counts only where `seen` has its bit.
struct Found {
    seen: SlotSet,
    sums: Vec<u128>,
}

impl Found {
    fn new() -> Self {
        Self { seen: SlotSet::default(), sums: vec![0; WINDOW] }
    }

    #[inline]
    fn give(&mut self, slot: usize, score: u128) {
        if self.seen.has(slot) {
            self.sums[slot] += score;
        } else {
            self.seen.insert(slot);
            self.sums[slot] = score;
        }
    }
}

/// Whether anything in a segment can match, by the words that it has. No list is opened for that.
fn can_match(plan: &Plan, at: usize) -> bool {
    match plan {
        Plan::Part(Part { look: Look::CutPhrase { .. }, slots, .. }) => {
            slots.iter().all(|slot| !slot.segments[at].is_empty())
        }
        Plan::Part(part) => !part.segments[at].is_empty(),
        Plan::Everything => true,
        Plan::Nothing => false,
        Plan::Group { all, any, .. } => {
            all.iter().all(|p| can_match(p, at))
                && (any.is_empty() || any.iter().any(|p| can_match(p, at)))
        }
    }
}

/// The parts of a plan that a segment needs to be read for.
fn needed_parts<'a>(plan: &'a Plan, at: usize, out: &mut Vec<&'a Part>) {
    if !can_match(plan, at) {
        return;
    }
    match plan {
        Plan::Part(part) => out.push(part),
        Plan::Everything | Plan::Nothing => {}
        Plan::Group { all, any, none, prefer } => {
            for plan in all.iter().chain(any).chain(none).chain(prefer) {
                needed_parts(plan, at, out);
            }
        }
    }
}

/// Common words that several lists have, each with a number. Where scores need the places of a word,
/// they are found once for all these lists.
#[derive(Default)]
struct Shared<'a> {
    numbers: FxHashMap<(u32, FieldMask), usize>,
    lists: Vec<SharedList<'a>>,
}

/// The scores of one word in one window. They come from a list of its own, because those of the parts
/// can be further on in the window.
struct SharedList<'a> {
    list: OnDisk<'a>,
    /// One more than the first document of the window, 0 before any.
    window: u32,
    /// Each document with the field flags of the word and its score.
    found: Vec<(u16, u8, f32)>,
}

/// With fewer documents to look at in a window, each list looks for itself.
const FEW_SLOTS: usize = if cfg!(test) { 1 } else { WINDOW / 4 };

fn shared_words<'a>(seg: &'a MmapSegment, at: usize, plan: &Plan) -> Shared<'a> {
    let mut parts = Vec::new();
    needed_parts(plan, at, &mut parts);
    let mut known = KeyedSet::default();
    let mut shared = Shared::default();
    for part in parts {
        let needs_places =
            part.weights.is_some() || matches!(part.fields, FieldMask::Code | FieldMask::Body);
        if part.look != Look::Any || !part.scored || !needs_places {
            continue;
        }
        for meta in &part.segments[at] {
            let key = (meta.tid, part.fields);
            let is_common = meta.meta.df >= seg.meta.doc_count / 16;
            if is_common && !known.insert(key) && !shared.numbers.contains_key(&key) {
                shared.numbers.insert(key, shared.lists.len());
                let list = OnDisk::new(seg, meta, None);
                shared.lists.push(SharedList { list, window: 0, found: Vec::new() });
            }
        }
    }
    shared
}

/// Buffers that are used again for every window.
struct Reader<'a> {
    ticks: &'a Ticks<'a>,
    spare: Vec<Found>,
    window: ScoreWindow,
    places: Vec<u32>,
    all_places: Vec<Vec<u32>>,
    parts: Vec<f32>,
    shared: Vec<SharedList<'a>>,
}

impl<'a> Reader<'a> {
    fn new(ticks: &'a Ticks<'a>, shared: Vec<SharedList<'a>>) -> Self {
        let (spare, places, all_places) = (Vec::new(), Vec::new(), Vec::new());
        let (window, parts) = (ScoreWindow::default(), Vec::new());
        Self { ticks, spare, window, places, all_places, parts, shared }
    }

    fn take(&mut self) -> Found {
        let mut found = self.spare.pop().unwrap_or_else(Found::new);
        found.seen = SlotSet::default();
        found
    }

    /// No document before this one, from `from` on, matches.
    fn next<L: List>(node: &mut Node<'_, L>, from: u32) -> u32 {
        match node {
            Node::Everything => from,
            Node::Nothing => u32::MAX,
            Node::Part { lists, .. } => match lists {
                Lists::Open { lists, .. } => {
                    lists.iter_mut().map(|l| l.seek(from)).min().unwrap_or(u32::MAX)
                }
                Lists::Stretches(s) => s.next_doc(from),
                Lists::Cut(phrase) => phrase.next_doc(from),
                Lists::Every { lists, order, .. } => {
                    let mut at = from;
                    for &i in &*order {
                        at = at.max(lists[i].seek(at));
                    }
                    at
                }
            },
            Node::Group { all, any, .. } => {
                if all.is_empty() {
                    return any.iter_mut().map(|n| Self::next(n, from)).min().unwrap_or(from);
                }
                all.iter_mut().fold(from, |at, n| at.max(Self::next(n, at)))
            }
        }
    }

    /// No document of the window scores more than this.
    fn most<L: List>(node: &mut Node<'_, L>, base: u32, last: u32) -> f64 {
        match node {
            Node::Everything | Node::Nothing => 0.0,
            Node::Part { weigh, .. } if !weigh.scored => 0.0,
            // The bounds are for the weights that the index was built with.
            Node::Part { weigh: Weigh { weights: Some(_), .. }, .. } => f64::INFINITY,
            Node::Part { lists, .. } => match lists {
                // Reading the bounds of many lists takes longer than it saves.
                Lists::Open { lists, best: true, .. } if lists.len() > 8 => {
                    lists.iter().map(|l| f64::from(l.top())).fold(0.0, f64::max)
                }
                Lists::Open { lists, best: true, .. } => {
                    lists.iter_mut().map(|l| f64::from(l.most(base, last).0)).fold(0.0, f64::max)
                }
                Lists::Open { lists, near, .. } => {
                    let (sum, bonus) = most_together(lists, base, last);
                    sum + near.as_ref().map_or(0.0, |n| f64::from(n.unit) * bonus)
                }
                Lists::Stretches(s) => s.top,
                Lists::Cut(phrase) => phrase.top(),
                Lists::Every { cut_top: Some(top), .. } => *top,
                Lists::Every { lists, slop, near, .. } => {
                    let (sum, bonus) = most_together(lists, base, last);
                    match (slop, near) {
                        // In the title a phrase counts more.
                        (Some(_), _) if bonus >= 3.0 => sum * 2.5,
                        (_, Some(unit)) => sum + f64::from(*unit) * bonus,
                        _ => sum,
                    }
                }
            },
            Node::Group { all, any, prefer, .. } => {
                all.iter_mut().chain(any).chain(prefer).map(|n| Self::most(n, base, last)).sum()
            }
        }
    }

    /// Finds the matches among `within`. One that scores `cut` or less may be left out.
    fn find<L: List>(
        &mut self,
        node: &mut Node<'_, L>,
        base: u32,
        last: u32,
        within: &SlotSet,
        cut: f64,
    ) -> Found {
        self.ticks.tick(WINDOW_STEPS);
        let mut out = self.take();
        match node {
            Node::Nothing => {}
            Node::Everything => within.each(|slot| out.give(slot, 0)),
            Node::Part { lists: Lists::Open { lists, best, near }, weigh } => {
                for list in &mut *lists {
                    if weigh.weights.is_some() {
                        self.ticks.tick(WINDOW_STEPS * PLACES_STEPS);
                    }
                    self.scan(list, *weigh, *best, base, last, within);
                }
                let (window, all) = (&mut self.window, &mut self.all_places);
                window.drain(|slot, mut score, words, fields| {
                    let slot = slot as usize;
                    if let Some(near) = near.as_mut().filter(|_| words as usize == lists.len()) {
                        let most = max_prox_weight(fields);
                        if f64::from(score + near.unit * most) * SLACK <= cut {
                            return;
                        }
                        for list in &mut near.lists {
                            list.seek(base + slot as u32);
                        }
                        score += near.unit * closeness(&mut near.lists, all, self.ticks);
                    }
                    out.give(slot, whole_score(score));
                });
            }
            Node::Part { lists: Lists::Stretches(all), weigh } => {
                all.read(base, *weigh, &mut self.places, self.ticks);
                let first = (base - all.start) as usize;
                within.each(|slot| {
                    let at = first + slot;
                    if all.seen[at / 64] >> (at % 64) & 1 != 0 {
                        out.give(slot, whole_score(all.scores[at]));
                    }
                });
            }
            Node::Part { lists: Lists::Cut(phrase), weigh } => {
                phrase.read(base, *weigh, &mut self.places, self.ticks);
                within.each(|slot| {
                    if let Some(score) = phrase.score(base + slot as u32) {
                        out.give(slot, whole_score(score));
                    }
                });
            }
            Node::Part {
                lists:
                    Lists::Every {
                        lists,
                        order,
                        same,
                        slop,
                        cjk_cont,
                        prefer_exact_end,
                        near,
                        places,
                        cut_top,
                    },
                weigh,
            } => {
                let cut = if cut_top.is_some() { f64::MIN } else { cut };
                let (ticks, steps) = (self.ticks, 1 + lists.len() as u32 / 4);
                let mut hit = |lists: &mut [L], slot| {
                    ticks.tick(steps);
                    let score = match slop {
                        None => self.words(lists, *weigh, *near, places, cut),
                        Some(slop) => phrase(
                            lists,
                            (order, same),
                            *slop,
                            cjk_cont,
                            *prefer_exact_end,
                            places,
                            *weigh,
                            cut,
                            ticks,
                        ),
                    };
                    if let Some(score) = score {
                        out.give(slot, whole_score(score));
                    }
                };
                each_with_all(lists, order, base, last, within, &mut hit);
            }
            Node::Group { all, any, none, prefer } => {
                self.group([all, any, none, prefer], base, last, within, cut, &mut out);
            }
        }
        out
    }

    /// Adds the scores of one list to the window, where `within` has the document.
    #[inline]
    fn scan<L: List>(
        &mut self,
        list: &mut L,
        weigh: Weigh,
        best: bool,
        base: u32,
        last: u32,
        within: &SlotSet,
    ) {
        let Some(first) = within.first_from(0) else { return };
        if let Some(number) = list.shared().filter(|_| within.count() >= FEW_SLOTS) {
            let shared = &mut self.shared[number];
            if shared.window != base + 1 {
                shared.window = base + 1;
                shared.found.clear();
                let list = &mut shared.list;
                let mut doc = list.seek(base);
                while doc <= last {
                    if let Some(score) = weigh.word(list, &mut self.places, self.ticks) {
                        shared.found.push(((doc - base) as u16, (list.tf() & 7) as u8, score));
                    }
                    doc = list.next();
                }
            }
            for &(slot, fields, score) in &shared.found {
                if within.has(slot.into()) {
                    self.window.add(slot.into(), score, fields.into());
                }
            }
            return;
        }
        let mut doc = list.seek(base + first as u32);
        // Most searches need only a look at what is packed with the frequency.
        let bits = match weigh.fields {
            FieldMask::All => Some(0),
            FieldMask::TitleAndCode => Some(1),
            FieldMask::Title => Some(2),
            FieldMask::Heading => Some(4),
            FieldMask::Code | FieldMask::Body => None,
        };
        let bits = bits.filter(|_| weigh.weights.is_none() && !best);
        while doc <= last {
            let slot = (doc - base) as usize;
            if !within.has(slot) {
                match within.first_from(slot + 1) {
                    Some(next) => doc = list.seek(base + next as u32),
                    None => return,
                }
                continue;
            }
            if let Some(bits) = bits {
                let tf = list.tf();
                if tf & bits == bits {
                    self.window.add(slot, bm25f_score_from_qtf(list.idf(), tf), tf);
                }
            } else if let Some(score) = weigh.word(list, &mut self.places, self.ticks) {
                if best {
                    self.window.raise(slot, score);
                } else {
                    let fields = list.tf();
                    self.window.add(slot, score, fields);
                }
            }
            doc = list.next();
        }
    }

    /// The score of a document that has every word, if each is in a field that counts.
    fn words<L: List>(
        &mut self,
        lists: &mut [L],
        weigh: Weigh,
        near: Option<f32>,
        places: &mut Vec<Vec<u32>>,
        cut: f64,
    ) -> Option<f32> {
        self.parts.clear();
        let mut fields = 7u32;
        for list in &mut *lists {
            self.parts.push(weigh.word(list, &mut self.places, self.ticks)?);
            fields &= list.tf();
        }
        let score = self.parts.iter().sum::<f32>();
        let Some(unit) = near else { return Some(score) };
        if f64::from(score + unit * max_prox_weight(fields as u8)) * SLACK <= cut {
            return None;
        }
        Some(score + unit * closeness(lists, places, self.ticks))
    }

    fn group<L: List>(
        &mut self,
        [all, any, none, prefer]: [&mut Vec<Node<'_, L>>; 4],
        base: u32,
        last: u32,
        within: &SlotSet,
        cut: f64,
        out: &mut Found,
    ) {
        // What the other parts can add to each one.
        let bounded = cut > 0.0 && !all.is_empty();
        let mut others: Vec<f64> = Vec::new();
        let mut raise = 0.0;
        if cut > 0.0 {
            raise = prefer.iter_mut().map(|n| Self::most(n, base, last)).sum::<f64>();
        }
        if bounded {
            others.extend(all.iter_mut().map(|n| Self::most(n, base, last)));
            let sum = others.iter().sum::<f64>() + raise;
            for most in &mut others {
                *most = sum - *most;
            }
        }
        out.seen = *within;
        for (i, node) in all.iter_mut().enumerate() {
            let cut = if bounded { cut - others[i] } else { f64::MIN };
            let found = self.find(node, base, last, &out.seen, cut);
            found.seen.each(|slot| {
                let before = if i == 0 { 0 } else { out.sums[slot] };
                out.sums[slot] = before + found.sums[slot];
            });
            out.seen = found.seen;
            self.spare.push(found);
            if out.seen.is_empty() {
                return;
            }
        }
        if all.is_empty() {
            out.seen = SlotSet::default();
            for node in any {
                let found = self.find(node, base, last, within, f64::MIN);
                found.seen.each(|slot| out.give(slot, found.sums[slot]));
                self.spare.push(found);
            }
        }
        if cut > 0.0 && raise < cut {
            let seen = out.seen;
            let least = cut - raise;
            seen.each(|slot| {
                if f64::from(from_whole_score(out.sums[slot])) * SLACK <= least {
                    out.seen.remove(slot);
                }
            });
        }
        for node in none {
            if out.seen.is_empty() {
                return;
            }
            let found = self.find(node, base, last, &out.seen, f64::MIN);
            out.seen.subtract(&found.seen);
            self.spare.push(found);
        }
        for node in prefer {
            if out.seen.is_empty() {
                return;
            }
            let found = self.find(node, base, last, &out.seen, f64::MIN);
            found.seen.each(|slot| out.sums[slot] += found.sums[slot]);
            self.spare.push(found);
        }
    }

    /// Finds the score of each node for some documents, which are in order and each with the place of
    /// its scores.
    fn score_each<L: List>(
        &mut self,
        mut nodes: Vec<Node<'_, L>>,
        docs: Vec<(u32, usize)>,
        scores: &mut [Vec<(bool, f32)>],
    ) {
        for docs in docs.chunk_by(|a, b| a.0 & !WINDOW_LAST == b.0 & !WINDOW_LAST) {
            let base = docs[0].0 & !WINDOW_LAST;
            let within = window_of(docs.iter().map(|d| d.0), base);
            for (part, node) in nodes.iter_mut().enumerate() {
                let found = self.find(node, base, base + WINDOW_LAST, &within, f64::MIN);
                for &(doc, of) in docs {
                    let slot = (doc - base) as usize;
                    if found.seen.has(slot) {
                        scores[of][part] = (true, from_whole_score(found.sums[slot]));
                    }
                }
                self.spare.push(found);
            }
        }
    }

    /// Calls `hit` with each match from `lo` to `hi`, stopping as soon as `hit` returns
    /// `ControlFlow::Break(())`. `allowed` gives the documents of a window that may match, and
    /// `next` the first of them from a document on. `cut` is the score to beat.
    fn walk<L: List>(
        &mut self,
        root: &mut Node<'_, L>,
        (lo, hi): (u32, u32),
        next: impl Fn(u32) -> Option<u32>,
        allowed: impl Fn(u32, u32) -> SlotSet,
        cut: impl Fn() -> f32,
        mut hit: impl FnMut(u32, u128) -> ControlFlow<()>,
    ) {
        let mut from = lo;
        while from <= hi {
            let at = Self::next(root, from);
            let Some(at) = (at <= hi).then(|| next(at)).flatten().filter(|at| *at <= hi) else {
                return;
            };
            let base = at & !WINDOW_LAST;
            let last = hi.min(base + WINDOW_LAST);
            from = last.saturating_add(1);
            let cut = f64::from(cut());
            if cut > 0.0 && Self::most(root, base, last) * SLACK <= cut {
                continue;
            }
            #[cfg(test)]
            COMBINED_WINDOWS_VISITED.set(COMBINED_WINDOWS_VISITED.get() + 1);
            let cut = if cut > 0.0 { cut / SLACK } else { f64::MIN };
            let within = allowed(at, last);
            let found = self.find(root, base, last, &within, cut);
            let stopped =
                found.seen.try_each(|slot| hit(base + slot as u32, found.sums[slot])).is_break();
            self.spare.push(found);
            if stopped {
                return;
            }
        }
    }
}

/// How much closeness counts in the document of all `lists`: up to 3 in the title, 2 in the code and 1
/// in the body.
fn closeness<L: List>(lists: &mut [L], places: &mut Vec<Vec<u32>>, ticks: &Ticks<'_>) -> f32 {
    places.resize_with(places.len().max(lists.len()), Vec::new);
    let mut slices = [&[][..]; MAX_BOOSTED_TERMS];
    for ((list, places), slice) in lists.iter_mut().zip(places).zip(&mut slices) {
        list.places(places, ticks);
        *slice = places;
    }
    best_weighted_proximity_masked(&slices[..lists.len()], 0b1111, ticks).unwrap_or(0.0)
}

/// The highest sum that documents of a window have for all `lists`, and the highest closeness.
fn most_together<L: List>(lists: &mut [L], base: u32, last: u32) -> (f64, f64) {
    let (mut sum, mut fields, mut all) = (0.0, 7u32, true);
    for list in lists {
        let (most, in_fields) = list.most(base, last);
        sum += f64::from(most);
        fields &= in_fields;
        all &= most > 0.0;
    }
    (sum, if all { f64::from(max_prox_weight(fields as u8)) } else { 0.0 })
}

/// Calls `hit` for each document in `within` that all lists have.
fn each_with_all<L: List>(
    lists: &mut [L],
    order: &[usize],
    base: u32,
    last: u32,
    within: &SlotSet,
    hit: &mut impl FnMut(&mut [L], usize),
) {
    let mut slot = within.first_from(0);
    'docs: while let Some(at) = slot {
        let doc = base + at as u32;
        for &i in order {
            let next = lists[i].seek(doc);
            if next > last {
                return;
            }
            if next > doc {
                slot = within.first_from((next - base) as usize);
                continue 'docs;
            }
        }
        hit(lists, at);
        slot = within.first_from(at + 1);
    }
}

/// The score of a document that has every word of a phrase, if they stand together there.
#[expect(clippy::too_many_arguments, reason = "internal combined phrase scorer")]
fn phrase<L: List>(
    lists: &mut [L],
    (order, same): (&[usize], &[usize]),
    slop: u32,
    cjk_cont: &[bool],
    prefer_exact_end: bool,
    places: &mut [Vec<u32>],
    weigh: Weigh,
    cut: f64,
    ticks: &Ticks<'_>,
) -> Option<f32> {
    let (mut score, mut flags) = (0.0f32, 7u32);
    for &i in same {
        let list = &mut lists[i];
        let tf = list.tf();
        score += bm25f_score_from_qtf(list.idf(), tf);
        flags &= tf;
    }
    let maybe = match weigh.fields {
        FieldMask::Title => flags & 2 != 0,
        FieldMask::Heading => flags & 4 != 0,
        FieldMask::TitleAndCode | FieldMask::Code => flags & 1 != 0,
        FieldMask::All | FieldMask::Body => true,
    };
    // Bit 1 says that every word is in the title.
    let most = if flags & 2 != 0 { score * 2.5 } else { score };
    if !maybe || (weigh.weights.is_none() && f64::from(most) * SLACK <= cut) {
        return None;
    }
    let mut weighted = 0.0f32;
    if let Some(weights) = weigh.weights {
        for &i in same {
            let list = &mut lists[i];
            // Words outside the wanted fields count too.
            list.places(&mut places[0], ticks);
            let (title, code, body, heading) = count_field_tfs(&places[0]);
            weighted += bm25f_weighted_score(list.idf(), title, code, body, heading, weights);
        }
        score = weighted;
    }
    for (n, &i) in order.iter().enumerate() {
        lists[i].places(&mut places[i], ticks);
        if !weigh.all_places() {
            places[i].retain(|&p| weigh.has(p));
        }
        if places[i].is_empty() {
            return None;
        }
        if n == 1 && slop == 0 && same.len() > 2 {
            let (a, b) = (order[0], order[1]);
            let cont_b = (b > 0).then(|| cjk_cont.get(b).copied().unwrap_or(false));
            if !has_pair_at_delta(&places[a], &places[b], b as i32 - a as i32, cont_b) {
                return None;
            }
        }
    }
    let mut few = [&[][..]; 16];
    let many: Vec<&[u32]>;
    let found = if let Some(few) = few.get_mut(..same.len()) {
        few.iter_mut().zip(same).for_each(|(to, &i)| *to = &places[i]);
        &*few
    } else {
        many = same.iter().map(|&i| places[i].as_slice()).collect();
        &many
    };
    if prefer_exact_end && slop == 0 {
        let (in_title, exact_end) = find_phrase_exact_end(found, cjk_cont, ticks)?;
        let out = if in_title { score * 2.5 } else { score };
        return Some(if exact_end { out } else { out * 0.01 });
    }
    let (in_title, _) = find_phrase(found, slop, cjk_cont, ticks)?;
    Some(if in_title { score * 2.5 } else { score })
}

/// The words of each place of a phrase that is cut, and in how many documents they are.
/// Each slot with how many entries its lists have, and with its word when it has only one here.
fn open_cut_phrase<'a, L: List, W: Eq + Hash>(
    slots: Vec<(Slot<'a, L>, u64, Option<W>)>,
    slop: u32,
    part: &'a Part,
) -> Opened<'a, L> {
    if slots.iter().any(|(slot, ..)| slot.words == 0) {
        return (Node::Nothing, 0);
    }
    let weigh = Weigh { fields: part.fields, weights: part.weights, scored: part.scored };
    // A word that is there twice is read once. What a pattern stands for differs from place to place, so
    // only the lists that are opened say what is the same.
    let mut first: KeyedMap<W, usize> = KeyedMap::default();
    let (mut same, mut docs, mut opened) = (Vec::new(), Vec::new(), Vec::new());
    for (i, (slot, entries, word)) in slots.into_iter().enumerate() {
        same.push(word.map_or(i, |word| *first.entry(word).or_insert(i)));
        docs.push(entries);
        opened.push(slot);
    }
    let slots = opened;
    let mut order: Vec<usize> = (0..slots.len()).filter(|&i| same[i] == i).collect();
    crate::sort::stable_by(&mut order, |&a, &b| docs[a].cmp(&docs[b]));
    // It reads every list of a stretch at once.
    let cost = order.iter().map(|&i| docs[i]).sum();
    // When each end stands for just one word, intersect the lists directly. This avoids
    // reopening each list to read places and sorting them again for every stretch.
    if part.weights.is_none() && slots.len() <= MOST_OPEN && slots.iter().all(|s| s.words == 1) {
        let top = slots.iter().map(|s| f64::from(s.top)).sum::<f64>() * 2.5;
        let places = vec![Vec::new(); slots.len()];
        let lists = slots.into_iter().map(|s| (s.open)(0)).collect();
        let lists = Lists::Every {
            lists,
            order,
            same,
            places,
            slop: Some(slop),
            cjk_cont: &part.cjk_cont,
            prefer_exact_end: part.prefer_exact_end,
            cut_top: Some(top),
            near: None,
        };
        return (Node::Part { lists, weigh }, cost);
    }
    (
        Node::Part {
            lists: Lists::Cut(CutPhrase::new(slots, order, same, slop, &part.cjk_cont)),
            weigh,
        },
        cost,
    )
}

/// For each stem the place of the first that is the same.
fn first_of_same(stems: &[String]) -> Vec<usize> {
    let mut first: KeyedMap<&String, usize> = KeyedMap::default();
    stems.iter().enumerate().map(|(i, stem)| *first.entry(stem).or_insert(i)).collect()
}

/// Opens the lists of a part in one segment.
fn open_on_disk<'a>(
    seg: &'a MmapSegment,
    at: usize,
    part: &'a Part,
    shared: &Shared<'_>,
) -> Opened<'a, OnDisk<'a>> {
    if let Look::CutPhrase { slop } = part.look {
        let words = part.slots.iter().map(|s| &s.segments[at][..]);
        let words = words.map(|metas: &'a [ScoredMeta]| {
            let open = Box::new(move |n: usize| OnDisk::new(seg, &metas[n], None));
            let top = metas.iter().map(|m| m.max_score).fold(0.0, f32::max);
            let docs = metas.iter().map(|m| u64::from(m.meta.df)).sum();
            let word = if let [one] = metas { Some(one.tid) } else { None };
            (Slot { open, words: metas.len(), top }, docs, word)
        });
        return open_cut_phrase(words.collect(), slop, part);
    }
    let bp = BitPacker4x::new();
    let metas = &part.segments[at];
    if metas.is_empty() {
        return (Node::Nothing, 0);
    }
    let weigh = Weigh { fields: part.fields, weights: part.weights, scored: part.scored };
    let cost = metas.iter().map(|m| u64::from(m.meta.df));
    let can_share = part.look == Look::Any && part.scored;
    let open = |m: &ScoredMeta| {
        let number = shared.numbers.get(&(m.tid, part.fields)).copied();
        OnDisk::new(seg, m, number.filter(|_| can_share))
    };
    let (lists, cost) = match part.look {
        Look::Every | Look::Phrase { .. } => {
            let same = first_of_same(&part.stems);
            let mut order: Vec<usize> = (0..metas.len()).filter(|&i| same[i] == i).collect();
            ScoredMeta::rarest_first(&mut order, metas);
            let slop = if let Look::Phrase { slop } = part.look { Some(slop) } else { None };
            // Reading places takes longer than reading documents.
            let least = cost.min().unwrap_or(0) * if slop.is_some() { 8 } else { 1 };
            let places = vec![Vec::new(); if slop.is_some() { metas.len() } else { 0 }];
            let lists = metas.iter().map(open).collect();
            (
                Lists::Every {
                    lists,
                    order,
                    same,
                    slop,
                    cjk_cont: &part.cjk_cont,
                    prefer_exact_end: part.prefer_exact_end,
                    cut_top: None,
                    near: part.near,
                    places,
                },
                least,
            )
        }
        look if metas.len() <= MOST_OPEN || part.near.is_some() => {
            let lists = metas.iter().map(open).collect();
            // Only documents with every word get the bonus.
            let near = part.near.filter(|_| metas.len() == part.stems.len());
            let near = near.map(|unit| Near { unit, lists: metas.iter().map(open).collect() });
            (Lists::Open { lists, best: look == Look::Best, near }, cost.sum())
        }
        look => {
            let best = look == Look::Best;
            let tops = metas.iter().map(|m| f64::from(m.max_score));
            // Most of very many words are in one document only, which is known without a list.
            let first = |m: &ScoredMeta| if m.meta.is_pulsed() { m.meta.pulsed_doc() } else { 0 };
            let stretches = Stretches {
                bp,
                metas,
                postings: &seg.postings,
                positions: &seg.positions,
                next: metas.iter().map(first).collect(),
                later: 0,
                best,
                top: if best { tops.fold(0.0, f64::max) } else { tops.sum() },
                start: u32::MAX,
                seen: Vec::new(),
                scores: Vec::new(),
            };
            (Lists::Stretches(stretches), cost.sum())
        }
    };
    (Node::Part { lists, weigh }, cost)
}

/// The same in one of the tables in memory.
fn open_in_memory<'a>(table: &'a L0Part<'a>, part: &'a Part) -> Opened<'a, InMemory<'a>> {
    if let Look::CutPhrase { slop } = part.look {
        let words = part.slots.iter().map(|slot| {
            let here = slot.stems.iter().zip(&*slot.idfs);
            let here =
                here.filter_map(|(stem, &idf)| Some((stem, (&table.postings.get(stem)?[..], idf))));
            let (stems, lists): (Vec<&String>, Vec<(&'a [L0Posting], f32)>) = here.unzip();
            let word = if let [one] = stems[..] { Some(one) } else { None };
            let (words, docs) = (lists.len(), lists.iter().map(|l| l.0.len() as u64).sum());
            let open = Box::new(move |n: usize| {
                let (rest, idf) = lists[n];
                InMemory { part: table, rest, idf }
            });
            (Slot { open, words, top: f32::INFINITY }, docs, word)
        });
        return open_cut_phrase(words.collect(), slop, part);
    }
    let weigh = Weigh { fields: part.fields, weights: part.weights, scored: part.scored };
    let open = |(stem, &idf): (&String, &f32)| {
        let rest = table.postings.get(stem)?.as_slice();
        Some(InMemory { part: table, rest, idf })
    };
    let lists = part.stems.iter().zip(&*part.idfs).map(open);
    let each = matches!(part.look, Look::Every | Look::Phrase { .. });
    let lists: Vec<InMemory<'a>> = if each {
        lists.collect::<Option<_>>().unwrap_or_default()
    } else {
        lists.flatten().collect()
    };
    if lists.is_empty() {
        return (Node::Nothing, 0);
    }
    let cost = lists.iter().map(|l| l.rest.len() as u64);
    let (cost, least) = (cost.clone().sum(), cost.min().unwrap_or(0));
    if !each {
        let near = part.near.filter(|_| lists.len() == part.stems.len());
        let near = near.map(|unit| Near { unit, lists: lists.clone() });
        let lists = Lists::Open { lists, best: part.look == Look::Best, near };
        return (Node::Part { lists, weigh }, cost);
    }
    let same = first_of_same(&part.stems);
    let mut order: Vec<usize> = (0..lists.len()).filter(|&i| same[i] == i).collect();
    crate::sort::stable_by(&mut order, |&a, &b| lists[a].rest.len().cmp(&lists[b].rest.len()));
    let slop = if let Look::Phrase { slop } = part.look { Some(slop) } else { None };
    let places = vec![Vec::new(); if slop.is_some() { lists.len() } else { 0 }];
    (
        Node::Part {
            lists: Lists::Every {
                lists,
                order,
                same,
                slop,
                cjk_cont: &part.cjk_cont,
                prefer_exact_end: part.prefer_exact_end,
                cut_top: None,
                near: part.near,
                places,
            },
            weigh,
        },
        least,
    )
}

fn window_of(docs: impl Iterator<Item = u32>, base: u32) -> SlotSet {
    let mut slots = SlotSet::default();
    docs.for_each(|doc| slots.insert((doc - base) as usize));
    slots
}

/// The best matches of one segment, and how many there are.
#[expect(clippy::too_many_arguments, reason = "as every scorer of a segment")]
pub(super) fn search_segment(
    seg: &MmapSegment,
    at: usize,
    plan: &Plan,
    sort_by: SortBy,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    start: Cutoff<'_>,
    count_all: bool,
    facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let (lo, hi) = filter_doc_bounds(filter_bm, filter_range).unwrap_or((0, u32::MAX));
    let hi = hi.min(seg.meta.doc_count - 1);
    let shared = shared_words(seg, at, plan);
    let (mut root, _) =
        open_plan(plan, &|p| can_match(p, at), &mut |part| open_on_disk(seg, at, part, &shared));
    let mut reader = Reader::new(start.ticks, shared.lists);
    let by_score = sort_by == SortBy::Relevance;
    let collect = facet_bm_out.is_some() || !by_score;
    let max_matches = start.max_matches();
    let mut matched = collect.then(|| DocCollector::new(seg, max_matches));
    let mut heap = TopK::new(limit);
    let (threshold, mut total) = (Cell::new(0.0f32), 0);
    let gone = !tombstones.is_empty();
    reader.walk(
        &mut root,
        (lo, hi),
        |doc| filter_bm.map_or(Some(doc), |bm| bm.range(doc..).next()),
        |from, last| {
            let base = from & !WINDOW_LAST;
            match filter_bm {
                Some(bm) => window_of(bm.range(from..=last), base),
                None => SlotSet::range(from.max(lo) - base, last - base),
            }
        },
        || {
            threshold.set(threshold.get().max(start.now()));
            if count_all {
                0.0
            } else {
                threshold.get()
            }
        },
        |doc, sum| {
            if gone && tombstones.contains(doc) {
                return ControlFlow::Continue(());
            }
            total += 1;
            if total > max_matches {
                return ControlFlow::Break(());
            }
            if let Some(matched) = &mut matched {
                matched.insert(doc);
            }
            if by_score {
                let score = from_whole_score(sum);
                let mut least = threshold.get();
                push_top_k(&mut heap, &mut least, limit, doc, score, None, true);
                threshold.set(least);
                start.offer(score);
            }
            ControlFlow::Continue(())
        },
    );
    if total > max_matches {
        return (Vec::new(), total);
    }
    let matched = matched.map(DocCollector::into_bitmap);
    let docs = match &matched {
        Some(matched) if !by_score => {
            select_sorted_docs(seg, matched, None, sort_by, limit, start.ticks)
        }
        _ => heap.into_sorted(start.ticks),
    };
    if let (Some(out), Some(matched)) = (facet_bm_out, matched) {
        *out = Some(matched);
    }
    (docs, total)
}

/// The best matches in memory, and how many there are.
#[expect(clippy::too_many_arguments, reason = "as every scorer of a segment")]
pub(super) fn search_memory(
    l0: &L0Memtable,
    clock: &Clock,
    plan: &Plan,
    filter: &FilterSpec,
    exclude: L0Exclude<'_>,
    sort_by: SortBy,
    limit: usize,
    max_matches: u64,
    facets_out: Option<&mut L0Counts>,
) -> (Vec<L0Hit>, u64) {
    let tables = l0.read();
    let ticks = Ticks::new(clock);
    let (mut page, mut total) = (Page::new(sort_by, limit, &ticks), 0);
    let mut facets = facets_out.as_deref().map(FacetCounter::new);
    for table in tables.iter() {
        if total > max_matches {
            break;
        }
        let Some(hi) = (table.docs.len() as u32).checked_sub(1) else { continue };
        let wanted = Wanted::new(table, &ticks, filter, exclude, FieldMask::All, None);
        let (mut root, docs) = open_plan(plan, &|_| true, &mut |part| open_in_memory(table, part));
        let listed = wanted.listed(docs);
        let from_on = |places: &[u32], from| places.partition_point(|&place| place < from);
        Reader::new(&ticks, Vec::new()).walk(
            &mut root,
            (0, hi),
            |from| listed.map_or(Some(from), |all| all.get(from_on(all, from)).copied()),
            |from, last| match listed {
                Some(all) => {
                    let here = &all[from_on(all, from)..from_on(all, last + 1)];
                    window_of(here.iter().copied(), from & !WINDOW_LAST)
                }
                None => SlotSet::range(from & WINDOW_LAST, last & WINDOW_LAST),
            },
            || 0.0,
            |place, sum| {
                if !wanted.allows(place) {
                    return ControlFlow::Continue(());
                }
                total += 1;
                if total > max_matches {
                    return ControlFlow::Break(());
                }
                let doc = &table.docs[place as usize].doc;
                if let Some(facets) = &mut facets {
                    facets.add(doc, table.base + place);
                }
                page.offer(table, place, from_whole_score(sum), None);
                ControlFlow::Continue(())
            },
        );
    }
    if total > max_matches {
        return (Vec::new(), total);
    }
    if let (Some(out), Some(facets)) = (facets_out, facets) {
        facets.finish(out, &ticks);
    }
    (page.finish(), total)
}

/// The documents of each segment, and the places in memory, that a search leaves out which has only
/// `none`. `counted` has its words when it is over several indexes.
pub(super) fn left_out(
    part: super::Part<'_>,
    schema: &IndexSchema,
    search: &QueryKind,
    counted: Option<&Weights>,
) -> (Vec<RoaringBitmap>, FxHashSet<u32>) {
    let super::Part { segments, l0, clock, .. } = part;
    let planner = Planner {
        segments,
        l0,
        clock,
        schema,
        analyzer: Analyzer::new(schema.language),
        documents: documents(segments, l0).max(1) as u32,
        customer: None,
        weights: None,
        near: false,
        counted,
        keep: false,
        similar: None,
    };
    let plan = planner.plan(search, &mut Vec::new());
    let in_segments: Vec<RoaringBitmap> = {
        let of_segment = |(at, seg): (usize, &Arc<MmapSegment>)| {
            if seg.meta.doc_count == 0 {
                return RoaringBitmap::new();
            }
            let ticks = &Ticks::new(clock);
            let (start, mut left) = (Cutoff::new(0.0, None, ticks), None);
            let all = SegmentTombstones::default();
            search_segment(
                seg,
                at,
                &plan,
                SortBy::IdAsc,
                None,
                None,
                &all,
                1,
                start,
                true,
                Some(&mut left),
            );
            let mut out = RoaringBitmap::new();
            out.insert_range(0..seg.meta.doc_count);
            out - left.unwrap_or_default()
        };
        #[cfg(target_family = "wasm")]
        {
            segments.iter().enumerate().map(of_segment).collect()
        }
        #[cfg(not(target_family = "wasm"))]
        {
            segments.par_iter().enumerate().map(|x| clock.thread(|| of_segment(x))).collect()
        }
    };
    let of_table = |t: &L0Part<'_>| t.base..t.base + t.docs.len() as u32;
    let mut in_memory: FxHashSet<u32> = l0.read().iter().flat_map(of_table).collect();
    let (filter, nothing) = (FilterSpec::default(), L0Exclude::Stems(&[]));
    let most = in_memory.len().max(1);
    let (left, _) =
        search_memory(l0, clock, &plan, &filter, nothing, SortBy::IdAsc, most, u64::MAX, None);
    for hit in left {
        in_memory.remove(&hit.slot);
    }
    (in_segments, in_memory)
}

/// Every part of a plan, those that are left out as well.
fn parts_in<'a>(plan: &'a Plan, out: &mut Vec<&'a Part>) {
    match plan {
        Plan::Part(part) => out.push(part),
        Plan::Everything | Plan::Nothing => {}
        Plan::Group { all, any, none, prefer } => {
            for plan in all.iter().chain(any).chain(none).chain(prefer) {
                parts_in(plan, out);
            }
        }
    }
}

/// Whether a document matches, by what is known of its parts, which `scores` has in the order of
/// `parts_in`. Parts of a group that does not match give nothing.
fn credit(plan: &Plan, scores: &mut std::slice::IterMut<'_, (bool, f32)>) -> bool {
    match plan {
        Plan::Part(_) => scores.next().is_some_and(|s| s.0),
        Plan::Everything => true,
        Plan::Nothing => false,
        Plan::Group { all, any, none, prefer } => {
            let mut parts = Vec::new();
            all.iter().chain(any).chain(none).chain(prefer).for_each(|p| parts_in(p, &mut parts));
            let (own, rest) = std::mem::take(scores).into_slice().split_at_mut(parts.len());
            *scores = rest.iter_mut();
            let mut own_scores = own.iter_mut();
            // All are asked, because each takes its scores.
            let mut count = |list: &[Plan]| {
                list.iter().map(|p| credit(p, &mut own_scores)).filter(|matches| *matches).count()
            };
            let (in_all, in_any, in_none) = (count(all), count(any), count(none));
            count(prefer);
            let matches = in_all == all.len() && (any.is_empty() || in_any > 0) && in_none == 0;
            if !matches {
                for (_, score) in own {
                    *score = 0.0;
                }
            }
            matches
        }
    }
}

/// For each hit whether it has each part that is not left out, and what the part adds to its score.
pub(super) fn score_parts(
    plan: &Plan,
    segments: &[Arc<MmapSegment>],
    l0: &L0Memtable,
    clock: &Clock,
    page: &[InternalHit],
) -> Vec<Vec<(bool, f32)>> {
    let mut parts = Vec::new();
    parts_in(plan, &mut parts);
    let mut scores = vec![vec![(false, 0.0f32); parts.len()]; page.len()];
    // The hits of each segment in the order of its documents, which lists are read in.
    let mut order: Vec<usize> = (0..page.len()).collect();
    InternalHit::by_segment(&mut order, page);
    let ticks = Ticks::new(clock);
    let mut reader = Reader::new(&ticks, Vec::new());
    let tables = l0.read();
    for hits in order.chunk_by(|&a, &b| page[a].seg_idx == page[b].seg_idx) {
        let at = page[hits[0]].seg_idx;
        if let Some(seg) = segments.get(at) {
            let nodes = parts.iter().map(|p| open_on_disk(seg, at, p, &Shared::default()).0);
            let hits = hits.iter().map(|&i| (page[i].internal_doc, i));
            reader.score_each(nodes.collect(), hits.collect(), &mut scores);
            continue;
        }
        for table in tables.iter() {
            let places = table.base..table.base + table.docs.len() as u32;
            let nodes = parts.iter().map(|p| open_in_memory(table, p).0);
            let here = hits.iter().filter(|&&i| places.contains(&page[i].internal_doc));
            let hits = here.map(|&i| (page[i].internal_doc - table.base, i));
            reader.score_each(nodes.collect(), hits.collect(), &mut scores);
        }
    }
    for scores in &mut scores {
        credit(plan, &mut scores.iter_mut());
        let mut shown = parts.iter().map(|p| p.scored);
        scores.retain(|_| shown.next() == Some(true));
    }
    scores
}

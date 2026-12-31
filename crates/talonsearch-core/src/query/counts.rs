//! Counts of own fields for a search.
//!
//! A count ignores the filter on its own field, so that a page can offer the other brands next to the
//! chosen one. So when a counted field has a filter, a second search finds the documents that pass
//! without the filters on any counted field, in no order and without scores. For each field these are
//! then narrowed by the filters on the other counted ones.

use super::filter::resolve_filter_cached;
use super::sorted::{unsorted, Only};
use super::{Gathered, Part, Ranked};
use crate::clock::{Clock, GroupBudget, Ticks};
use crate::doc::{FacetCounts, FilterSpec, SearchRequest, SortBy};
use crate::own::tally::{finish, having, Found, Tally};
use crate::own::{Few, FieldCounts, OwnCount, OwnFilter};
use crate::segment::CachedFilter;
use rayon::prelude::*;
use roaring::RoaringBitmap;
use std::borrow::Cow;
use std::collections::BTreeMap;

/// Below this much work, in documents that are looked at, waking other threads takes longer.
const PARALLEL_DOCS: u64 = 200_000;

/// Which documents a search found in one index.
#[derive(Debug, Default)]
pub(super) struct Matched {
    /// Of a segment, given by its number.
    pub(super) segments: Vec<(usize, RoaringBitmap)>,
    /// The slots of those in memory.
    pub(super) slots: Vec<u32>,
}

impl Matched {
    fn len(&self) -> u64 {
        self.segments.iter().map(|(_, docs)| docs.len()).sum::<u64>() + self.slots.len() as u64
    }
}

/// The searches to run for one that counts own fields: the one for the hits, and one for the documents to
/// count when they are not those of the first.
pub(super) fn searches(req: &SearchRequest) -> (Cow<'_, SearchRequest>, Option<SearchRequest>) {
    if req.facets.is_empty() {
        return (Cow::Borrowed(req), None);
    }
    let is_counted = |filter: &OwnFilter| req.facets.iter().any(|c| c.field() == filter.field());
    if !req.filter.has_own_matching(&is_counted) {
        return (Cow::Borrowed(req), None);
    }
    let filter = req.filter.without_own_matching(&is_counted);
    let wide = SearchRequest {
        filter,
        sort_by: SortBy::IdAsc,
        sort: Few::NONE,
        after: Few::NONE,
        group_by: None,
        limit: 1,
        offset: 0,
        need_exact_total: false,
        need_facets: false,
        enable_proximity_boost: false,
        explain: false,
        ..req.clone()
    };
    (Cow::Owned(SearchRequest { facets: Few::NONE, ..req.clone() }), Some(wide))
}

/// Runs the searches for one index: `first` finds the hits, and `second`, if it is needed, only the
/// documents to count, beside it. Gives these, when they are not the ones that the first found.
pub(super) fn rank_and_match(
    req: &SearchRequest,
    first: impl FnOnce(&SearchRequest) -> Ranked,
    second: impl FnOnce(&SearchRequest) -> Ranked + Send,
    clock: &Clock,
) -> (Ranked, Option<Matched>) {
    let (hits, wide) = searches(req);
    let Some(wide) = wide else {
        return (first(&unsorted(&hits)), None);
    };
    #[cfg(target_family = "wasm")]
    let (ranked, matched) = {
        let _ = clock;
        let ranked = first(&unsorted(&hits));
        let matched = if ranked.group_overflow {
            Matched::default()
        } else {
            *second(&wide).matched.unwrap_or_default()
        };
        (ranked, matched)
    };
    #[cfg(not(target_family = "wasm"))]
    let (ranked, matched) = if req.group_by.is_some() {
        let ranked = first(&unsorted(&hits));
        let matched = if ranked.group_overflow {
            Matched::default()
        } else {
            *second(&wide).matched.unwrap_or_default()
        };
        (ranked, matched)
    } else {
        let mut matched = Matched::default();
        let ranked = rayon::in_place_scope(|scope| {
            scope.spawn(|_| {
                matched = clock.thread(|| *second(&wide).matched.unwrap_or_default());
            });
            first(&unsorted(&hits))
        });
        (ranked, matched)
    };
    (ranked, Some(matched))
}

/// What the search found of one field in one segment or in memory.
enum Source<'a> {
    Segment(&'a Part<'a>, usize, Found<'a>),
    Memory(&'a Part<'a>, Cow<'a, [u32]>),
}

fn tally<'a>(source: &Source<'a>, wanted: &OwnCount, clock: &Clock) -> Vec<Tally<'a>> {
    match source {
        Source::Segment(part, at, docs) => {
            vec![Tally::of_segment(&part.segments[*at], docs, wanted, clock)]
        }
        Source::Memory(part, slots) => part.l0.tally(slots, wanted, clock),
    }
}

/// The documents that also pass the filters on the other counted fields.
fn sources<'a>(
    parts: &'a [Part<'a>],
    found: &'a [Matched],
    others: &FilterSpec,
) -> Vec<Source<'a>> {
    let mut all = Vec::new();
    for (part, matched) in parts.iter().zip(found) {
        let others = part.filter_for(others);
        for (at, docs) in &matched.segments {
            let seg = &part.segments[*at];
            let docs = match resolve_filter_cached(seg, &others, &Ticks::new(part.clock)) {
                None => Cow::Borrowed(docs),
                Some(CachedFilter::Empty) => continue,
                Some(CachedFilter::Range(first, last)) => {
                    let mut range = RoaringBitmap::new();
                    range.insert_range(first..=last);
                    Cow::Owned(docs & range)
                }
                Some(CachedFilter::Bitmap(allowed)) => Cow::Owned(docs & &*allowed),
                Some(CachedFilter::Exclude(excluded)) => Cow::Owned(docs - &*excluded),
            };
            all.push(Source::Segment(part, *at, Found::new(docs, seg.meta.doc_count)));
        }
        if !matched.slots.is_empty() {
            let slots = if others.is_empty() {
                Cow::Borrowed(&matched.slots[..])
            } else {
                Cow::Owned(part.l0.passing(&matched.slots, &others, part.clock))
            };
            all.push(Source::Memory(part, slots));
        }
    }
    all
}

/// The counts that a search asks for, of all its indexes together.
pub(super) fn count(
    parts: &[Part<'_>],
    found: &[Matched],
    req: &SearchRequest,
) -> Option<BTreeMap<String, FieldCounts>> {
    if req.facets.is_empty() {
        return None;
    }
    let clock = parts.first()?.clock;
    let is_counted = |filter: &OwnFilter| req.facets.iter().any(|c| c.field() == filter.field());
    let any_has_counted =
        req.filter.any_groups().iter().any(|g| g.iter().any(|b| b.has_own_matching(&is_counted)));
    let filtered: Vec<&OwnFilter> = req.filter.own.iter().filter(|f| is_counted(f)).collect();
    let total_matched: u64 = found.iter().map(Matched::len).sum();
    // Unfiltered facets borrow `all` when no counted field is filtered; a single filtered field
    // also borrows `all` because excluding itself leaves no filters.
    let need_all = !any_has_counted
        && (filtered.is_empty()
            || filtered.iter().all(|filter| filter.field() == filtered[0].field()));
    let all = need_all.then(|| sources(parts, found, &FilterSpec::default()));
    // When at least one counted field is filtered at root (and none in `any`), every counted field
    // without its own filter shares the same narrowed set.
    let has_unfiltered_facet = !any_has_counted
        && !filtered.is_empty()
        && req.facets.iter().any(|c| !filtered.iter().any(|f| f.field() == c.field()));
    let shared_narrowed = has_unfiltered_facet.then(|| {
        let own: Few<OwnFilter> = filtered.iter().map(|&filter| filter.clone()).collect();
        sources(parts, found, &FilterSpec { own, ..FilterSpec::default() })
    });
    let of_field = |wanted: &OwnCount| {
        let narrowed;
        let sources = if any_has_counted {
            let effective = req.filter.without_own_matching(&|f| f.field() == wanted.field());
            narrowed = sources(parts, found, &effective);
            &narrowed
        } else if filtered.is_empty() {
            all.as_ref().unwrap()
        } else if !filtered.iter().any(|filter| filter.field() == wanted.field()) {
            shared_narrowed.as_ref().unwrap()
        } else {
            let others = filtered.iter().filter(|filter| filter.field() != wanted.field());
            let own: Few<OwnFilter> = others.map(|&filter| filter.clone()).collect();
            if own.is_empty() {
                all.as_ref().unwrap()
            } else {
                narrowed = sources(parts, found, &FilterSpec { own, ..FilterSpec::default() });
                &narrowed
            }
        };
        let tally = |source| clock.thread(|| tally(source, wanted, clock));
        #[cfg(target_family = "wasm")]
        let tallies: Vec<Tally<'_>> = sources.iter().flat_map(tally).collect();
        #[cfg(not(target_family = "wasm"))]
        let tallies: Vec<Tally<'_>> = if total_matched < PARALLEL_DOCS {
            sources.iter().flat_map(tally).collect()
        } else {
            sources.par_iter().flat_map_iter(tally).collect()
        };
        let counts = finish(
            wanted,
            &tallies,
            |shown| {
                let filter =
                    FilterSpec { own: vec![shown.clone()].into(), ..FilterSpec::default() };
                let having = |source: &Source<'_>| match source {
                    Source::Segment(part, at, docs) => {
                        having(&part.segments[*at], &docs.docs, shown, &Ticks::new(clock))
                    }
                    Source::Memory(part, slots) => {
                        part.l0.passing(slots, &filter, clock).len() as u64
                    }
                };
                #[cfg(target_family = "wasm")]
                {
                    sources.iter().map(having).sum()
                }
                #[cfg(not(target_family = "wasm"))]
                {
                    sources.par_iter().map(|source| clock.thread(|| having(source))).sum()
                }
            },
            clock,
        );
        clock.takes_strict(|| crate::doc::field_count_bytes(&counts));
        (wanted.name.clone(), counts)
    };
    #[cfg(target_family = "wasm")]
    let _ = total_matched;
    #[cfg(target_family = "wasm")]
    {
        let mut out = BTreeMap::new();
        for wanted in req.facets.iter() {
            let (name, counts) = of_field(wanted);
            out.insert(name, counts);
        }
        Some(out)
    }
    #[cfg(not(target_family = "wasm"))]
    Some(if req.facets.len() == 1 || total_matched < PARALLEL_DOCS {
        let mut out = BTreeMap::new();
        for wanted in req.facets.iter() {
            let (name, counts) = of_field(wanted);
            out.insert(name, counts);
        }
        out
    } else {
        req.facets.par_iter().map(|wanted| clock.thread(|| of_field(wanted))).collect()
    })
}

impl<'a> Gathered<'a> {
    /// For a search that wants the counts of the built-in fields, the documents it finds, or neither.
    pub(super) fn new(
        req: &SearchRequest,
        only: Option<&'a Only>,
        group_budget: Option<&'a GroupBudget>,
        bounded_readers: bool,
    ) -> Self {
        Self {
            only,
            built_in: req.need_facets.then(FacetCounts::default),
            matched: (!req.facets.is_empty() || !req.sort.is_empty()).then(Box::default),
            group_budget,
            bounded_readers,
        }
    }

    #[inline]
    pub(super) fn group_exceeded(&self) -> bool {
        self.group_budget.is_some_and(GroupBudget::exceeded)
    }

    #[inline]
    pub(super) fn max_matches(&self) -> u64 {
        self.group_budget.map_or(u64::MAX, GroupBudget::remaining)
    }

    #[inline]
    pub(super) fn cap_limit(&self, fetch_limit: usize) -> usize {
        self.group_budget.map_or(fetch_limit, |b| fetch_limit.min(b.remaining_cap()))
    }

    #[inline]
    pub(super) fn record_candidates(&self, count: u64) -> bool {
        self.group_budget.is_some_and(|b| b.add(count))
    }

    pub(super) const fn is_wanted(&self) -> bool {
        self.built_in.is_some() || self.matched.is_some()
    }
}

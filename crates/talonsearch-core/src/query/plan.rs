//! Looks up what a combined search asks for: each part of its tree with the words that it stands for,
//! where they are and how much they count.

use super::cursor::ScoredMeta;
use super::expand::{
    expand_everywhere, expand_weighed, non_cjk_stems_of_len_everywhere, surfaces_near_everywhere,
    Lookup, Pattern, Searched,
};
use super::many::{FuzzyCompoundSlots, Weights};
use super::parts::{Mark, Shown};
use super::scorers::{MAX_BOOSTED_TERMS, PROXIMITY_SHARE};
use super::{
    customer_idfs, customer_idfs_and_present, lookup_terms_across_segments, Part as SearchPart,
};
use crate::analyzer::{
    byte_edits_bounded, cjk_cluster_len, is_cjk_compound, is_cjk_start, lowercase, words,
    words_grouped_cjk, words_with_cont, Analyzer,
};
use crate::checked::stop;
use crate::clock::{Clock, Stopped, Ticks};
use crate::combined::{in_fields, is_cjk_bigram, needs_cjk_fuzzy_plan, text_of};
use crate::doc::{FieldMask, FieldWeights, QueryKind};
use crate::keyed::{KeyedMap, KeyedSet};
use crate::memtable::L0Memtable;
use crate::schema::IndexSchema;
use crate::segment::MmapSegment;
use std::mem::take;
use std::sync::Arc;

/// How the words of a part make a match, and its score.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Look {
    /// Any of them. The scores add up.
    Any,
    /// Any of them. The best counts, because a pattern can stand for thousands of words.
    Best,
    /// Each of them.
    Every,
    Phrase {
        slop: u32,
    },
    /// A phrase whose words are in `Part::slots`, of which the first or last stands for many.
    CutPhrase {
        slop: u32,
    },
}

/// One part of the tree, with its words looked up everywhere.
pub(super) struct Part {
    pub(super) look: Look,
    pub(super) fields: FieldMask,
    /// `None` also in a part that is left out: it counts wherever it is.
    pub(super) weights: Option<FieldWeights>,
    pub(super) scored: bool,
    /// The bonus of a list of words that stand close together, before the field counts.
    pub(super) near: Option<f32>,
    /// For a phrase that is cut, the words of each of its places.
    pub(super) slots: Vec<Meant>,
    /// Per-term CJK continuation flags for exact phrases.
    pub(super) cjk_cont: Vec<bool>,
    /// When true on `Look::Phrase { slop: 0 }`, occurrences whose final token ends the contiguous
    /// CJK run (`cont_next == 0`) keep full score while continuing extensions are discounted.
    pub(super) prefer_exact_end: bool,
    /// For each segment the words that it has. Empty when the part matches nothing there.
    pub(super) segments: Arc<Vec<Vec<ScoredMeta>>>,
    /// The words and how much each counts, to look them up in memory.
    pub(super) stems: Arc<Vec<String>>,
    pub(super) idfs: Arc<Vec<f32>>,
}

/// The tree of a search, ready to be read in any segment.
pub(super) enum Plan {
    Part(Part),
    Everything,
    Nothing,
    Group { all: Vec<Plan>, any: Vec<Plan>, none: Vec<Plan>, prefer: Vec<Plan> },
}

/// The index and the options that all parts share.
pub(super) struct Planner<'a> {
    pub(super) segments: &'a [Arc<MmapSegment>],
    pub(super) l0: &'a L0Memtable,
    pub(super) clock: &'a Clock,
    pub(super) schema: &'a IndexSchema,
    pub(super) analyzer: Analyzer,
    pub(super) documents: u32,
    pub(super) customer: Option<u32>,
    pub(super) weights: Option<FieldWeights>,
    /// Whether words that stand close together raise a document.
    pub(super) near: bool,
    /// The words of the search and how much each counts, when that was found over several indexes.
    pub(super) counted: Option<&'a Weights>,
    /// The words near those of the search, which it also takes.
    pub(super) similar: Option<&'a super::near::Near>,
    /// Also gives the words of each pattern, for snippets and explanations.
    pub(super) keep: bool,
}

/// A pattern in lowercase, by which its words are kept.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Asked {
    Start(String),
    End(String),
    Inside(String),
    Typo(String, u8),
}

impl Asked {
    pub(super) fn pattern(&self, analyzer: Analyzer) -> Pattern<'_> {
        match self {
            Self::Start(start) => Pattern::Prefix(start),
            Self::End(end) => Pattern::End(end),
            Self::Inside(part) => Pattern::Parts(std::slice::from_ref(part)),
            Self::Typo(word, max_dist) => Pattern::Typo { word, max_dist: *max_dist, analyzer },
        }
    }
}

/// The words that one pattern stands for.
#[derive(Clone)]
pub(super) struct Meant {
    pub(super) segments: Arc<Vec<Vec<ScoredMeta>>>,
    /// Those in memory, and how much they count.
    pub(super) stems: Arc<Vec<String>>,
    pub(super) idfs: Arc<Vec<f32>>,
    /// All of them, if they are kept.
    words: Arc<Vec<Searched>>,
}

/// The patterns of a search, each in its fields.
type Patterns = KeyedMap<(Asked, FieldMask), Meant>;

fn patterns_in(query: &QueryKind, out: &mut Vec<(Asked, FieldMask)>) {
    let fields = query.field_mask();
    match query {
        QueryKind::Prefix { prefix, prefer_exact, .. } => {
            let lower = lowercase(prefix);
            if is_cjk_compound(&lower) {
                if let Some((last, _)) = words_with_cont(&lower).last() {
                    if !is_cjk_bigram(last) {
                        out.push((Asked::Start(last.to_owned()), fields));
                    }
                }
            } else if !(*prefer_exact && is_cjk_bigram(&lower)) {
                out.push((Asked::Start(lower), fields));
            }
        }
        QueryKind::Infix { needle, .. } => out.push((Asked::Inside(lowercase(needle)), fields)),
        QueryKind::InfixTerms { needles, .. } => {
            out.extend(
                needles
                    .iter()
                    .map(|n| lowercase(n))
                    .filter(|n| n.len() >= 2)
                    .map(|n| (Asked::Inside(n), fields)),
            );
        }
        QueryKind::Fuzzy { term, max_dist, .. } if needs_cjk_fuzzy_plan(term, *max_dist) => {}
        QueryKind::Fuzzy { term, max_dist, .. } => {
            out.push((Asked::Typo(lowercase(term), *max_dist), fields));
        }
        QueryKind::Combined { all, any, none, prefer, .. } => {
            for part in all.iter().chain(any).chain(none).chain(prefer) {
                patterns_in(part, out);
            }
        }
        QueryKind::Phrase { terms, open_start, open_end, .. } => {
            let [first, last] = [terms.first(), terms.last()].map(|t| t.map(|t| lowercase(t)));
            out.extend(first.filter(|_| *open_start).map(|t| (Asked::End(t), fields)));
            out.extend(last.filter(|_| *open_end).map(|t| (Asked::Start(t), fields)));
        }
        QueryKind::Terms { .. } | QueryKind::MatchAll => {}
    }
}

/// Collects global distance-partitioned slot stem lists for every fuzzy CJK compound in `query`
/// across all participating indexes so cross-index surface spellings (such as `leaving東京` in
/// index A and `leave東京` in index B) resolve consistently everywhere.
pub(super) fn collect_fuzzy_compounds(
    parts: &[SearchPart<'_>],
    schema: &IndexSchema,
    query: &QueryKind,
) -> Vec<FuzzyCompoundSlots> {
    fn gather(query: &QueryKind, out: &mut Vec<(String, u8, FieldMask)>) {
        match query {
            QueryKind::Fuzzy { term, max_dist, field_mask, .. }
                if needs_cjk_fuzzy_plan(term, *max_dist) =>
            {
                out.push((term.clone(), *max_dist, *field_mask));
            }
            QueryKind::Combined { all, any, none, prefer, .. } => {
                for child in all.iter().chain(any).chain(none).chain(prefer) {
                    gather(child, out);
                }
            }
            _ => {}
        }
    }

    let mut asked = Vec::new();
    gather(query, &mut asked);
    if asked.is_empty() {
        return Vec::new();
    }
    let Some(clock) = parts.first().map(|p| p.clock) else {
        return Vec::new();
    };
    let sources: Vec<(&[Arc<MmapSegment>], &L0Memtable)> =
        parts.iter().map(|p| (p.segments, p.l0)).collect();
    let analyzer = Analyzer::new(schema.language);
    let mut seen: KeyedSet<(String, u8, FieldMask)> = KeyedSet::default();
    let mut out = Vec::new();
    for (term, max_dist, field_mask) in asked {
        if !seen.insert((term.clone(), max_dist, field_mask)) {
            continue;
        }
        let query_text = format!("{term}~{max_dist}");
        let parts_slots = compute_fuzzy_compound_slots(
            &sources,
            analyzer,
            clock,
            &term,
            max_dist,
            field_mask,
            &query_text,
        );
        out.push(FuzzyCompoundSlots { term, max_dist, field_mask, parts: parts_slots });
    }
    out
}

/// Computes the deduplicated, distance-ordered slot stem lists for one fuzzy CJK compound across
/// `sources`, composing up to `max_dist.min(2)` boundary-changing edits (including two 1-byte
/// insertions/deletions at distinct boundaries such as `東京駅~2` -> `東x京y駅`).
#[cold]
#[inline(never)]
fn compute_fuzzy_compound_slots(
    sources: &[(&[Arc<MmapSegment>], &L0Memtable)],
    analyzer: Analyzer,
    clock: &Clock,
    term: &str,
    max_dist: u8,
    field_mask: FieldMask,
    query_text: &str,
) -> Vec<Vec<Vec<String>>> {
    const MAX_CJK_DFS_STEPS: usize = 65_536;
    const MAX_CJK_CHAINS: usize = 512;
    const MAX_FUZZY_VARIANTS: usize = 512;
    const MAX_FUZZY_PARTS: usize = 512;
    const MAX_FUZZY_TOTAL_SLOTS: usize = 4_096;
    const MAX_COMBINE_VISITS: usize = 4_096;

    type InternalEdge<'a> = (&'a str, &'a str, u8);
    type InternalMap<'a> = KeyedMap<&'a str, Vec<InternalEdge<'a>>>;
    type NearCache = KeyedMap<(String, u8), Vec<(String, String, u8)>>;

    #[derive(Clone, PartialEq, Eq, Hash)]
    enum Run {
        NonCjk(String),
        Cjk(String),
        AnyNonCjk(usize),
    }

    #[derive(Clone)]
    enum RunOption {
        One(Vec<String>),
        Slots(Vec<Vec<String>>),
    }

    fn merge_runs(runs: Vec<Run>) -> Vec<Run> {
        let mut out: Vec<Run> = Vec::with_capacity(runs.len());
        for run in runs {
            if let (Some(Run::Cjk(prev)), Run::Cjk(next)) = (out.last_mut(), &run) {
                prev.push_str(next);
            } else {
                out.push(run);
            }
        }
        out
    }

    struct FuzzyBudget<'a> {
        query_text: &'a str,
        ticks: &'a Ticks<'a>,
        dfs_steps: usize,
        cjk_chains: usize,
        combine_visits: usize,
        total_slots: usize,
    }

    impl FuzzyBudget<'_> {
        #[cold]
        fn stop_words(&self) -> ! {
            stop(Stopped::Words(self.query_text.to_owned()).into())
        }

        fn take_dfs_step(&mut self) {
            self.dfs_steps += 1;
            self.ticks.tick(1);
            if self.dfs_steps > MAX_CJK_DFS_STEPS {
                self.stop_words();
            }
        }

        fn take_cjk_chain(&mut self) {
            if self.cjk_chains >= MAX_CJK_CHAINS {
                self.stop_words();
            }
            self.cjk_chains += 1;
        }

        fn take_combine_visit(&mut self) {
            self.combine_visits += 1;
            self.ticks.tick(1);
            if self.combine_visits > MAX_COMBINE_VISITS {
                self.stop_words();
            }
        }

        fn take_part(&mut self, part_count: usize, slots: usize) {
            if part_count >= MAX_FUZZY_PARTS
                || self.total_slots.saturating_add(slots) > MAX_FUZZY_TOTAL_SLOTS
            {
                self.stop_words();
            }
            self.total_slots += slots;
        }
    }

    #[expect(clippy::too_many_arguments, reason = "bounded DFS over internal CJK overlap clusters")]
    fn cjk_spine_dfs<'a>(
        depth: usize,
        curr_mid: &'a str,
        spine_cost: u8,
        rem_d: u8,
        left_buckets: &[Vec<String>; 3],
        internal: &[InternalMap<'a>],
        right_by_mid: &KeyedMap<&'a str, [Vec<String>; 3]>,
        budget: &mut FuzzyBudget<'_>,
        mid_stems: &mut Vec<String>,
        by_cost: &mut [Vec<RunOption>],
    ) {
        if depth == internal.len() {
            let Some(right_buckets) = right_by_mid.get(curr_mid) else {
                return;
            };
            let left_budget = rem_d - spine_cost;
            for d0 in 0..=left_budget {
                let left_stems = &left_buckets[usize::from(d0)];
                if left_stems.is_empty() {
                    continue;
                }
                for dm in 0..=(left_budget - d0) {
                    let right_stems = &right_buckets[usize::from(dm)];
                    if right_stems.is_empty() {
                        continue;
                    }
                    budget.take_cjk_chain();
                    let mut slots = Vec::with_capacity(mid_stems.len() + 2);
                    slots.push(left_stems.clone());
                    for stem in mid_stems.iter() {
                        slots.push(vec![stem.clone()]);
                    }
                    slots.push(right_stems.clone());
                    let total_cost = usize::from(spine_cost + d0 + dm);
                    if total_cost < by_cost.len() {
                        by_cost[total_cost].push(RunOption::Slots(slots));
                    }
                }
            }
            return;
        }
        let Some(edges) = internal[depth].get(curr_mid) else {
            return;
        };
        for &(next_mid, stem, edge_cost) in edges {
            budget.take_dfs_step();
            if spine_cost + edge_cost > rem_d {
                continue;
            }
            mid_stems.push(stem.to_owned());
            cjk_spine_dfs(
                depth + 1,
                next_mid,
                spine_cost + edge_cost,
                rem_d,
                left_buckets,
                internal,
                right_by_mid,
                budget,
                mid_stems,
                by_cost,
            );
            mid_stems.pop();
        }
    }

    fn combine_runs(
        idx: usize,
        rem_cost: u8,
        per_run: &[Vec<Vec<RunOption>>],
        budget: &mut FuzzyBudget<'_>,
        chosen: &mut Vec<RunOption>,
        emit: &mut impl FnMut(&[RunOption], &mut FuzzyBudget<'_>),
    ) {
        budget.take_combine_visit();
        if idx == per_run.len() {
            if rem_cost == 0 {
                emit(chosen, budget);
            }
            return;
        }
        for cost in 0..=rem_cost {
            for opt in &per_run[idx][usize::from(cost)] {
                chosen.push(opt.clone());
                combine_runs(idx + 1, rem_cost - cost, per_run, budget, chosen, emit);
                chosen.pop();
            }
        }
    }

    let lower = lowercase(term);
    let toks: Vec<(&str, bool)> = words_with_cont(&lower).collect();
    if toks.is_empty() {
        return Vec::new();
    }
    let d = max_dist.min(2);
    if d == 0 {
        let exact = toks.iter().map(|&(t, _)| vec![analyzer.stem_lower(t).into_owned()]).collect();
        return vec![exact];
    }

    let base_runs: Vec<Run> = words_grouped_cjk(&lower)
        .map(|w| {
            if w.chars().next().is_some_and(is_cjk_start) {
                Run::Cjk(w.to_owned())
            } else {
                Run::NonCjk(w.to_owned())
            }
        })
        .collect();
    if base_runs.is_empty() {
        return Vec::new();
    }

    let ticks = Ticks::new(clock);
    let mut near_cache: NearCache = KeyedMap::default();
    let mut wild_cache: KeyedMap<usize, Vec<String>> = KeyedMap::default();

    let mut get_near = |tok: &str, lim: u8| -> Vec<(String, String, u8)> {
        let key = (tok.to_owned(), lim);
        if let Some(cached) = near_cache.get(&key) {
            return cached.clone();
        }
        let res = surfaces_near_everywhere(sources, analyzer, tok, lim, field_mask, clock);
        near_cache.insert(key, res.clone());
        res
    };

    let mut get_wild = |len: usize| -> Vec<String> {
        if let Some(cached) = wild_cache.get(&len) {
            return cached.clone();
        }
        let res = non_cjk_stems_of_len_everywhere(sources, len, field_mask, clock);
        wild_cache.insert(len, res.clone());
        res
    };

    // Compose up to `d` boundary-changing edits (non-CJK deletions merging adjacent CJK runs, and
    // internal non-CJK insertions splitting CJK runs) via a deduplicated worklist keeping each
    // unique run sequence at its maximum remaining edit budget.
    let mut best_rem: KeyedMap<Vec<Run>, u8> = KeyedMap::default();
    let mut queue: std::collections::VecDeque<(Vec<Run>, u8)> = std::collections::VecDeque::new();
    let mut variant_order: Vec<Vec<Run>> = Vec::new();
    best_rem.insert(base_runs.clone(), d);
    queue.push_back((base_runs, d));

    while let Some((runs, rem)) = queue.pop_front() {
        ticks.tick(1);
        if best_rem.get(&runs).copied() != Some(rem) {
            continue;
        }
        variant_order.push(runs.clone());
        if rem == 0 {
            continue;
        }
        let mut enqueue = |next: Vec<Run>, next_rem: u8| {
            ticks.tick(1);
            let merged = merge_runs(next);
            if merged.is_empty() {
                return;
            }
            match best_rem.get(&merged).copied() {
                Some(prev) if next_rem <= prev => {}
                Some(_) => {
                    best_rem.insert(merged.clone(), next_rem);
                    queue.push_back((merged, next_rem));
                }
                None => {
                    if best_rem.len() >= MAX_FUZZY_VARIANTS {
                        stop(Stopped::Words(query_text.to_owned()).into());
                    }
                    best_rem.insert(merged.clone(), next_rem);
                    queue.push_back((merged, next_rem));
                }
            }
        };

        // 1. Delete any non-CJK run with byte length `<= rem`.
        if runs.len() > 1 {
            for (i, run) in runs.iter().enumerate() {
                if let Run::NonCjk(s) = run {
                    if s.len() <= usize::from(rem) {
                        let mut v = Vec::with_capacity(runs.len() - 1);
                        v.extend(runs[..i].iter().cloned());
                        v.extend(runs[i + 1..].iter().cloned());
                        enqueue(v, rem - s.len() as u8);
                    }
                }
            }
        }
        // 2. Insert a 1..=rem byte non-CJK token at any internal CJK cluster boundary (only when
        //    non-CJK tokens of that byte length exist in the index).
        for (i, run) in runs.iter().enumerate() {
            let Run::Cjk(s) = run else { continue };
            let mut pos = cjk_cluster_len(s);
            while pos < s.len() {
                let left = &s[..pos];
                let right = &s[pos..];
                for ins_len in 1..=usize::from(rem) {
                    if get_wild(ins_len).is_empty() {
                        continue;
                    }
                    let next_rem = rem - ins_len as u8;
                    let mut v = Vec::with_capacity(runs.len() + 2);
                    v.extend(runs[..i].iter().cloned());
                    v.push(Run::Cjk(left.to_owned()));
                    v.push(Run::AnyNonCjk(ins_len));
                    v.push(Run::Cjk(right.to_owned()));
                    v.extend(runs[i + 1..].iter().cloned());
                    enqueue(v, next_rem);
                }
                pos += cjk_cluster_len(&s[pos..]);
            }
        }
    }

    let mut seen_parts: KeyedSet<Vec<Vec<String>>> = KeyedSet::default();
    let mut out_parts: Vec<Vec<Vec<String>>> = Vec::new();
    let mut budget = FuzzyBudget {
        query_text,
        ticks: &ticks,
        dfs_steps: 0,
        cjk_chains: 0,
        combine_visits: 0,
        total_slots: 0,
    };

    for runs in variant_order {
        let Some(&rem_d) = best_rem.get(&runs) else { continue };
        let k = runs.len();
        let mut per_run: Vec<Vec<Vec<RunOption>>> = Vec::with_capacity(k);
        let mut possible = true;
        for run in &runs {
            let mut by_cost: Vec<Vec<RunOption>> = vec![Vec::new(); usize::from(rem_d) + 1];
            match run {
                Run::NonCjk(s) => {
                    let cands = get_near(s, rem_d);
                    let mut min_dist: KeyedMap<String, u8> = KeyedMap::default();
                    for (_, stem, dist) in cands {
                        min_dist
                            .entry(stem)
                            .and_modify(|prev| *prev = (*prev).min(dist))
                            .or_insert(dist);
                    }
                    let mut grouped: Vec<Vec<String>> = vec![Vec::new(); usize::from(rem_d) + 1];
                    for (stem, dist) in min_dist {
                        if usize::from(dist) < grouped.len() {
                            grouped[usize::from(dist)].push(stem);
                        }
                    }
                    for (cost, stems) in grouped.into_iter().enumerate() {
                        if !stems.is_empty() {
                            by_cost[cost].push(RunOption::One(stems));
                        }
                    }
                }
                Run::AnyNonCjk(len) => {
                    let stems = get_wild(*len);
                    if !stems.is_empty() {
                        by_cost[0].push(RunOption::One(stems));
                    }
                }
                Run::Cjk(s) => {
                    let bgs: Vec<&str> = words(s).collect();
                    if bgs.is_empty() {
                        possible = false;
                        break;
                    }
                    if bgs.len() == 1 {
                        let need_bg = is_cjk_bigram(bgs[0]);
                        let cands = get_near(bgs[0], rem_d);
                        let mut min_dist: KeyedMap<String, u8> = KeyedMap::default();
                        for (surf, stem, dist) in cands {
                            let ok = if need_bg {
                                is_cjk_bigram(&surf)
                            } else {
                                surf.chars().next().is_some_and(is_cjk_start)
                            };
                            if ok {
                                min_dist
                                    .entry(stem)
                                    .and_modify(|prev| *prev = (*prev).min(dist))
                                    .or_insert(dist);
                            }
                        }
                        let mut grouped: Vec<Vec<String>> =
                            vec![Vec::new(); usize::from(rem_d) + 1];
                        for (stem, dist) in min_dist {
                            if usize::from(dist) < grouped.len() {
                                grouped[usize::from(dist)].push(stem);
                            }
                        }
                        for (cost, stems) in grouped.into_iter().enumerate() {
                            if !stems.is_empty() {
                                by_cost[cost].push(RunOption::One(stems));
                            }
                        }
                    } else {
                        let mut raw_slots: Vec<Vec<(String, String, u8)>> =
                            Vec::with_capacity(bgs.len());
                        let mut ok_all = true;
                        for &bg in &bgs {
                            let cands: Vec<(String, String, u8)> = get_near(bg, rem_d)
                                .into_iter()
                                .filter(|(surf, _, _)| is_cjk_bigram(surf))
                                .collect();
                            if cands.is_empty() {
                                ok_all = false;
                                break;
                            }
                            raw_slots.push(cands);
                        }
                        if ok_all {
                            let mut q_clusters: Vec<&str> = Vec::with_capacity(bgs.len() + 1);
                            let mut q_pos = 0;
                            while q_pos < s.len() {
                                let clen = cjk_cluster_len(&s[q_pos..]);
                                q_clusters.push(&s[q_pos..q_pos + clen]);
                                q_pos += clen;
                            }
                            if q_clusters.len() == bgs.len() + 1 {
                                let m = bgs.len();
                                // Group outermost bigram slots by their connecting overlap cluster
                                // and outer cluster edit cost so `N x M` left/right variants form
                                // compact multi-stem `CutPhrase` slots instead of a Cartesian
                                // product.
                                let mut left_by_mid: KeyedMap<&str, (u8, [Vec<String>; 3])> =
                                    KeyedMap::default();
                                for (sf, st, _) in &raw_slots[0] {
                                    let c1 = cjk_cluster_len(sf);
                                    let x0 = &sf[..c1];
                                    let m1 = &sf[c1..];
                                    let Some(d0) = byte_edits_bounded(
                                        q_clusters[0].as_bytes(),
                                        x0.as_bytes(),
                                        rem_d,
                                    ) else {
                                        continue;
                                    };
                                    let Some(d1) = byte_edits_bounded(
                                        q_clusters[1].as_bytes(),
                                        m1.as_bytes(),
                                        rem_d,
                                    ) else {
                                        continue;
                                    };
                                    if d0 + d1 <= rem_d {
                                        let entry = left_by_mid.entry(m1).or_insert_with(|| {
                                            (d1, [Vec::new(), Vec::new(), Vec::new()])
                                        });
                                        entry.1[usize::from(d0)].push(st.clone());
                                    }
                                }
                                for (_, buckets) in left_by_mid.values_mut() {
                                    for b in buckets.iter_mut() {
                                        b.sort_unstable();
                                        b.dedup();
                                    }
                                }

                                let mut right_by_mid: KeyedMap<&str, [Vec<String>; 3]> =
                                    KeyedMap::default();
                                for (sf, st, _) in &raw_slots[m - 1] {
                                    let c1 = cjk_cluster_len(sf);
                                    let m_last = &sf[..c1];
                                    let xm = &sf[c1..];
                                    let Some(d_last) = byte_edits_bounded(
                                        q_clusters[m - 1].as_bytes(),
                                        m_last.as_bytes(),
                                        rem_d,
                                    ) else {
                                        continue;
                                    };
                                    let Some(dm) = byte_edits_bounded(
                                        q_clusters[m].as_bytes(),
                                        xm.as_bytes(),
                                        rem_d,
                                    ) else {
                                        continue;
                                    };
                                    if d_last + dm <= rem_d {
                                        let entry =
                                            right_by_mid.entry(m_last).or_insert_with(|| {
                                                [Vec::new(), Vec::new(), Vec::new()]
                                            });
                                        entry[usize::from(dm)].push(st.clone());
                                    }
                                }
                                for buckets in right_by_mid.values_mut() {
                                    for b in buckets.iter_mut() {
                                        b.sort_unstable();
                                        b.dedup();
                                    }
                                }

                                let mut internal: Vec<InternalMap<'_>> =
                                    Vec::with_capacity(m.saturating_sub(2));
                                for (idx, slot) in raw_slots[1..m - 1].iter().enumerate() {
                                    let target_next = q_clusters[idx + 2].as_bytes();
                                    let mut map: InternalMap<'_> = KeyedMap::default();
                                    for (sf, st, _) in slot {
                                        let c1 = cjk_cluster_len(sf);
                                        let m_i = &sf[..c1];
                                        let m_next = &sf[c1..];
                                        if let Some(d_next) = byte_edits_bounded(
                                            target_next,
                                            m_next.as_bytes(),
                                            rem_d,
                                        ) {
                                            map.entry(m_i).or_default().push((
                                                m_next,
                                                st.as_str(),
                                                d_next,
                                            ));
                                        }
                                    }
                                    for edges in map.values_mut() {
                                        crate::sort::unstable_by(edges, |a, b| {
                                            a.2.cmp(&b.2)
                                                .then_with(|| a.0.cmp(b.0))
                                                .then_with(|| a.1.cmp(b.1))
                                        });
                                        edges.dedup();
                                    }
                                    internal.push(map);
                                }

                                let mut m1_keys: Vec<(&str, u8)> =
                                    left_by_mid.iter().map(|(&m1, &(d1, _))| (m1, d1)).collect();
                                crate::sort::unstable_by(&mut m1_keys, |a, b| {
                                    a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0))
                                });

                                let mut mid_stems: Vec<String> =
                                    Vec::with_capacity(m.saturating_sub(2));
                                for (m1, d1) in m1_keys {
                                    budget.ticks.tick(1);
                                    let left_buckets = &left_by_mid[m1].1;
                                    cjk_spine_dfs(
                                        0,
                                        m1,
                                        d1,
                                        rem_d,
                                        left_buckets,
                                        &internal,
                                        &right_by_mid,
                                        &mut budget,
                                        &mut mid_stems,
                                        &mut by_cost,
                                    );
                                }
                            }
                        }
                    }
                }
            }
            if by_cost.iter().all(Vec::is_empty) {
                possible = false;
                break;
            }
            per_run.push(by_cost);
        }
        if !possible {
            continue;
        }

        let mut chosen: Vec<RunOption> = Vec::with_capacity(k);
        let mut emit = |chosen: &[RunOption], budget: &mut FuzzyBudget<'_>| {
            let mut slot_keys: Vec<Vec<String>> = Vec::new();
            for opt in chosen {
                match opt {
                    RunOption::One(stems) => {
                        let mut s = stems.clone();
                        s.sort_unstable();
                        s.dedup();
                        slot_keys.push(s);
                    }
                    RunOption::Slots(slots) => {
                        for stems in slots {
                            slot_keys.push(stems.clone());
                        }
                    }
                }
            }
            if !slot_keys.is_empty() && !seen_parts.contains(&slot_keys) {
                budget.take_part(out_parts.len(), slot_keys.len());
                seen_parts.insert(slot_keys.clone());
                out_parts.push(slot_keys);
            }
        };
        for total_b in 0..=rem_d {
            combine_runs(0, total_b, &per_run, &mut budget, &mut chosen, &mut emit);
        }
    }

    out_parts
}

/// The different patterns of a search, each with its fields.
pub(super) fn different_patterns(query: &QueryKind) -> Vec<(Asked, FieldMask)> {
    let mut asked = Vec::new();
    patterns_in(query, &mut asked);
    let mut seen = KeyedSet::default();
    asked.retain(|a| seen.insert(a.clone()));
    asked
}

/// The stems of all whole words of a search.
pub(super) fn stems_of_words(query: &QueryKind, schema: &IndexSchema, out: &mut Vec<String>) {
    let analyzer = Analyzer::new(schema.language);
    match query {
        QueryKind::Terms { terms, .. } => {
            out.extend(terms.iter().flat_map(|t| schema.synonyms.stems(&lowercase(t), analyzer)));
        }
        QueryKind::Phrase { terms, .. } => {
            out.extend(terms.iter().map(|t| analyzer.stem_owned(t)));
        }
        QueryKind::Combined { all, any, none, prefer, .. } => {
            for part in all.iter().chain(any).chain(none).chain(prefer) {
                stems_of_words(part, schema, out);
            }
        }
        QueryKind::Prefix { prefix, prefer_exact: true, .. } => {
            let lower = lowercase(prefix);
            if is_cjk_compound(&lower) {
                let toks: Vec<(&str, bool)> = words_with_cont(&lower).collect();
                for (i, &(tok, _)) in toks.iter().enumerate() {
                    if i + 1 == toks.len() && !is_cjk_bigram(tok) {
                        out.extend(schema.synonyms.stems_unsuppressed(tok, analyzer));
                    } else {
                        out.push(analyzer.stem_lower(tok).into_owned());
                    }
                }
            } else {
                out.extend(schema.synonyms.stems(&lower, analyzer));
            }
        }
        QueryKind::InfixTerms { needles, .. } => {
            for needle in needles {
                let lower = lowercase(needle);
                if !lower.is_empty() && lower.len() < 2 {
                    out.push(analyzer.stem_lower(&lower).into_owned());
                }
            }
        }
        QueryKind::Prefix { .. }
        | QueryKind::Infix { .. }
        | QueryKind::Fuzzy { .. }
        | QueryKind::MatchAll => {}
    }
}

/// Whether some part of `query` gives a score. Without one, all matches are equal.
pub(super) fn has_score(query: &QueryKind) -> bool {
    match query {
        QueryKind::MatchAll => false,
        QueryKind::Combined { all, any, prefer, .. } => {
            all.iter().chain(any).chain(prefer).any(has_score)
        }
        _ => true,
    }
}

impl Planner<'_> {
    /// `out` gets the words of the parts that are not left out, in the order of the tree.
    pub(super) fn plan(&self, query: &QueryKind, out: &mut Vec<Shown>) -> Plan {
        self.plan_one(query, true, &self.look_up_patterns(query), out)
    }

    /// Finds the words of all patterns together: a word is looked up once, however many of them it fits.
    fn look_up_patterns(&self, query: &QueryKind) -> Patterns {
        let mut asked: Vec<_> = different_patterns(query).into_iter().enumerate().collect();
        let mut out = Patterns::default();
        let look = Lookup::new(self.clock);
        while let Some(&(_, (_, fields))) = asked.first() {
            let (same, others): (Vec<_>, Vec<_>) =
                asked.into_iter().partition(|(_, a)| a.1 == fields);
            asked = others;
            // `Searched::patterns` has a bit for each of 64.
            for same in same.chunks(64) {
                let mut found = if let Some(counted) = self.counted {
                    let places = same.iter().map(|(n, _)| counted.stems.of_pattern[*n].clone());
                    let places: Vec<Vec<usize>> = places.collect();
                    expand_weighed(
                        self.segments,
                        self.l0,
                        look.clock,
                        counted,
                        &places,
                        false,
                        fields,
                    )
                } else {
                    let patterns: Vec<_> =
                        same.iter().map(|(_, (a, _))| a.pattern(self.analyzer)).collect();
                    expand_everywhere(
                        self.segments,
                        self.l0,
                        &look,
                        &patterns,
                        false,
                        fields,
                        self.documents,
                        self.customer,
                        self.keep,
                    )
                };
                for (i, (number, key)) in same.iter().enumerate() {
                    let here = |lists: &mut Vec<Vec<_>>| lists.get_mut(i).map(take);
                    let segments = found.segments.iter_mut().map(|s| here(s).unwrap_or_default());
                    let segments = Arc::new(segments.collect());
                    let in_memory = found.in_memory.get(i).into_iter().flatten();
                    let (stems, idfs): (Vec<_>, Vec<_>) = in_memory
                        .map(|&n| (found.memory_stems[n].clone(), found.memory_idfs[n]))
                        .unzip();
                    let words = if let Some(counted) = self.counted.filter(|_| self.keep) {
                        counted.words_of(*number)
                    } else {
                        let words = found.stems.iter().filter(|s| s.patterns >> i & 1 == 1);
                        let one =
                            |s: &Searched| Searched { patterns: 1, stem: s.stem.clone(), ..*s };
                        Arc::new(words.map(one).collect())
                    };
                    let (stems, idfs) = (Arc::new(stems), Arc::new(idfs));
                    out.insert(key.clone(), Meant { segments, stems, idfs, words });
                }
            }
        }
        out
    }

    fn part(&self, look: Look, fields: FieldMask, scored: bool) -> Part {
        Part {
            look,
            fields,
            weights: self.weights.map(FieldWeights::sanitized).filter(|_| scored),
            scored,
            near: None,
            slots: Vec::new(),
            cjk_cont: Vec::new(),
            prefer_exact_end: false,
            segments: Arc::default(),
            stems: Arc::default(),
            idfs: Arc::default(),
        }
    }

    fn words(&self, part: Part, stems: Vec<String>, text: String, out: &mut Vec<Shown>) -> Plan {
        if stems.is_empty() {
            return Plan::Nothing;
        }
        let (mut idfs, found, _) =
            lookup_terms_across_segments(self.segments, self.l0, self.documents, &stems);
        if let Some(counted) = self.counted {
            idfs = counted.of(&stems);
        } else if let Some(customer) = self.customer {
            idfs = customer_idfs(self.segments, self.l0, self.clock, customer, &stems, |seg, i| {
                found[seg][i]
            });
        }
        if self.keep && part.scored {
            let words = stems.iter().cloned().zip(idfs.iter().copied());
            let words = words.map(|(stem, idf)| Searched { stem, idf, patterns: 0 });
            let (mark, words) = if let Look::Phrase { slop } = part.look {
                let words = words.map(|word| Arc::new(vec![word])).collect();
                (Mark::Phrase { words, slop, cjk_cont: part.cjk_cont.clone() }, Arc::default())
            } else {
                (Mark::Stems, Arc::new(words.collect()))
            };
            let best = part.look == Look::Best;
            out.push(Shown { text, fields: part.fields, mark, words, best });
        }
        let near = part.near.map(|share| share * idfs.iter().sum::<f32>());
        let needs_each = matches!(part.look, Look::Every | Look::Phrase { .. });
        let segments = found.into_iter().map(|here| {
            let metas = here.into_iter().zip(&idfs);
            let metas =
                metas.map(|(m, &idf)| m.map(|(tid, m)| ScoredMeta::with_global_idf(tid, m, idf)));
            if needs_each {
                metas.collect::<Option<Vec<_>>>().unwrap_or_default()
            } else {
                metas.flatten().collect()
            }
        });
        let segments = Arc::new(segments.collect());
        Plan::Part(Part { near, segments, stems: Arc::new(stems), idfs: Arc::new(idfs), ..part })
    }

    /// The words near `stem`, of which the best counts, and none more than `stem` itself would.
    fn near_part(
        &self,
        stem: &str,
        list: &[(String, f32)],
        fields: FieldMask,
        out: &mut Vec<Shown>,
    ) -> Plan {
        let mut stems: Vec<String> = list.iter().map(|(s, _)| s.clone()).collect();
        stems.push(stem.to_owned());
        let (mut idfs, mut found, _) =
            lookup_terms_across_segments(self.segments, self.l0, self.documents, &stems);
        if let Some(counted) = self.counted {
            idfs = counted.of(&stems);
        } else if let Some(customer) = self.customer {
            idfs = customer_idfs(self.segments, self.l0, self.clock, customer, &stems, |seg, i| {
                found[seg][i]
            });
        }
        stems.pop();
        let most = idfs.pop().unwrap_or(f32::MAX);
        let first = idfs[0];
        for (idf, (_, factor)) in idfs.iter_mut().zip(list) {
            *idf = idf.min(first).min(most) * factor;
        }
        for here in &mut found {
            here.pop();
        }
        if self.keep {
            let words = stems.iter().cloned().zip(idfs.iter().copied());
            let words = words.map(|(stem, idf)| Searched { stem, idf, patterns: 0 });
            let (mark, words) = (Mark::Stems, Arc::new(words.collect()));
            out.push(Shown { text: format!("{stem}~"), fields, mark, words, best: true });
        }
        let segments = found.into_iter().map(|here| {
            let metas = here.into_iter().zip(&idfs);
            metas
                .filter_map(|(m, &idf)| m.map(|(t, m)| ScoredMeta::with_global_idf(t, m, idf)))
                .collect()
        });
        let segments = Arc::new(segments.collect());
        let part = self.part(Look::Best, fields, true);
        Plan::Part(Part { segments, stems: Arc::new(stems), idfs: Arc::new(idfs), ..part })
    }

    /// Builds a `Meant` slot for a `prefer_exact` prefix token: exact/stemmed forms (and optional
    /// direct synonyms) keep their full IDF while prefix-only stems are discounted below them.
    fn prefer_exact_slot(
        &self,
        lower: &str,
        fields: FieldMask,
        scored: bool,
        unsuppressed_synonyms: bool,
        patterns: &Patterns,
    ) -> Meant {
        /// Leaves so little on prefix-only stems that exact/stemmed matches rank ahead of them.
        const PREFIX_FALLBACK: f32 = 0.01;
        let meant = patterns.get(&(Asked::Start(lower.to_owned()), fields));
        let mut exact_stems: Vec<String> = if scored {
            if unsuppressed_synonyms {
                self.schema.synonyms.stems_unsuppressed(lower, self.analyzer)
            } else {
                self.schema.synonyms.stems(lower, self.analyzer)
            }
        } else {
            vec![self.analyzer.stem_lower(lower).into_owned()]
        };
        let mut seen = KeyedSet::default();
        exact_stems.retain(|s| seen.insert(s.clone()));
        let (mut exact_idfs, exact_found, _) =
            lookup_terms_across_segments(self.segments, self.l0, self.documents, &exact_stems);
        let exact_present: Vec<bool> = if let Some(counted) = self.counted {
            exact_idfs = counted.of(&exact_stems);
            exact_stems.iter().map(|s| counted.has(s)).collect()
        } else if let Some(customer) = self.customer {
            let (idfs, present) = customer_idfs_and_present(
                self.segments,
                self.l0,
                self.clock,
                customer,
                &exact_stems,
                |seg, i| exact_found[seg][i],
            );
            exact_idfs = idfs;
            present
        } else {
            (0..exact_stems.len())
                .map(|i| {
                    exact_found.iter().any(|seg| seg[i].is_some())
                        || self.l0.term_df(&exact_stems[i]) > 0
                })
                .collect()
        };
        let exact_floor = if scored {
            exact_idfs
                .iter()
                .zip(&exact_present)
                .filter_map(|(&idf, &present)| present.then_some(idf))
                .reduce(f32::min)
        } else {
            None
        };
        let discount = |idf: f32| match exact_floor {
            Some(floor) => idf.min(floor) * PREFIX_FALLBACK,
            None => idf,
        };

        let mut segments = Vec::with_capacity(self.segments.len());
        for (seg_idx, found_in_seg) in exact_found.iter().enumerate() {
            let mut added = vec![false; exact_stems.len()];
            let mut metas: Vec<ScoredMeta> = meant
                .and_then(|m| m.segments.get(seg_idx))
                .into_iter()
                .flatten()
                .map(|m| {
                    if let Some(j) =
                        found_in_seg.iter().position(|e| e.is_some_and(|(tid, _)| tid == m.tid))
                    {
                        added[j] = true;
                        ScoredMeta::with_global_idf(m.tid, m.meta, exact_idfs[j])
                    } else {
                        ScoredMeta::with_global_idf(m.tid, m.meta, discount(m.term_idf))
                    }
                })
                .collect();
            for (j, entry) in found_in_seg.iter().enumerate() {
                if !added[j] {
                    if let Some((tid, meta)) = *entry {
                        metas.push(ScoredMeta::with_global_idf(tid, meta, exact_idfs[j]));
                    }
                }
            }
            crate::sort::unstable_by(&mut metas, |a, b| a.tid.cmp(&b.tid));
            segments.push(metas);
        }

        let mut mem_stems: Vec<String> = Vec::new();
        let mut mem_idfs: Vec<f32> = Vec::new();
        if let Some(m) = meant {
            for (stem, &idf) in m.stems.iter().zip(m.idfs.iter()) {
                let adj = match exact_stems.iter().position(|s| s == stem) {
                    Some(j) => exact_idfs[j],
                    None => discount(idf),
                };
                mem_stems.push(stem.clone());
                mem_idfs.push(adj);
            }
        }
        for (stem, &idf) in exact_stems.iter().zip(&exact_idfs) {
            if self.l0.term_df(stem) > 0 && !mem_stems.iter().any(|s| s == stem) {
                mem_stems.push(stem.clone());
                mem_idfs.push(idf);
            }
        }

        let words = if self.keep && scored {
            let mut words: Vec<Searched> = meant
                .into_iter()
                .flat_map(|m| m.words.iter())
                .map(|w| match exact_stems.iter().position(|s| s == &w.stem) {
                    Some(j) => Searched { idf: exact_idfs[j], ..w.clone() },
                    None => Searched { idf: discount(w.idf), ..w.clone() },
                })
                .collect();
            for ((stem, &idf), &present) in exact_stems.iter().zip(&exact_idfs).zip(&exact_present)
            {
                if present && !words.iter().any(|w| w.stem == *stem) {
                    words.push(Searched { stem: stem.clone(), idf, patterns: 0 });
                }
            }
            Arc::new(words)
        } else {
            Arc::default()
        };

        Meant {
            segments: Arc::new(segments),
            stems: Arc::new(mem_stems),
            idfs: Arc::new(mem_idfs),
            words,
        }
    }

    /// Builds a `Meant` slot for spelling-corrected near words of `stem` (used inside positional
    /// compound prefixes when `allow_typos` corrects a dead non-CJK tail).
    #[cold]
    #[inline(never)]
    fn near_slot(&self, stem: &str, list: &[(String, f32)], scored: bool) -> Option<Meant> {
        let mut stems: Vec<String> = list.iter().map(|(s, _)| s.clone()).collect();
        if stems.is_empty() {
            return None;
        }
        stems.push(stem.to_owned());
        let (mut idfs, mut found, _) =
            lookup_terms_across_segments(self.segments, self.l0, self.documents, &stems);
        if let Some(counted) = self.counted {
            idfs = counted.of(&stems);
        } else if let Some(customer) = self.customer {
            idfs = customer_idfs(self.segments, self.l0, self.clock, customer, &stems, |seg, i| {
                found[seg][i]
            });
        }
        stems.pop();
        let most = idfs.pop().unwrap_or(f32::MAX);
        let first = idfs[0];
        for (idf, (_, factor)) in idfs.iter_mut().zip(list) {
            *idf = idf.min(first).min(most) * factor;
        }
        for here in &mut found {
            here.pop();
        }
        let mut any_hit = false;
        let segments: Vec<Vec<ScoredMeta>> = found
            .into_iter()
            .map(|here| {
                let mut metas: Vec<ScoredMeta> = here
                    .into_iter()
                    .zip(&idfs)
                    .filter_map(|(m, &idf)| {
                        m.map(|(t, meta)| ScoredMeta::with_global_idf(t, meta, idf))
                    })
                    .collect();
                crate::sort::unstable_by(&mut metas, |a, b| a.tid.cmp(&b.tid));
                any_hit |= !metas.is_empty();
                metas
            })
            .collect();
        let mut mem_stems = Vec::new();
        let mut mem_idfs = Vec::new();
        for (s, &idf) in stems.iter().zip(&idfs) {
            if self.l0.term_df(s) > 0 {
                any_hit = true;
                mem_stems.push(s.clone());
                mem_idfs.push(idf);
            }
        }
        if !any_hit {
            return None;
        }
        let words = if self.keep && scored {
            Arc::new(
                stems
                    .into_iter()
                    .zip(idfs)
                    .map(|(stem, idf)| Searched { stem, idf, patterns: 0 })
                    .collect(),
            )
        } else {
            Arc::default()
        };
        Some(Meant {
            segments: Arc::new(segments),
            stems: Arc::new(mem_stems),
            idfs: Arc::new(mem_idfs),
            words,
        })
    }

    /// A trailing prefix term that still includes the exact stem (and synonyms) at full weight,
    /// discounting prefix-only stems below it when any exact stem exists in the index. For a CJK
    /// or mixed-script compound (or a 2-cluster CJK bigram), keeps positional order, continuation
    /// flags, and field co-location while carrying exact-tail / exact-end preference onto the final
    /// slot.
    fn prefer_exact_prefix(
        &self,
        prefix: &str,
        query: &QueryKind,
        scored: bool,
        patterns: &Patterns,
        out: &mut Vec<Shown>,
    ) -> Plan {
        let fields = query.field_mask();
        let lower = lowercase(prefix);
        if lower.is_empty() {
            return self.pattern(Asked::Start(lower), query, scored, patterns, out);
        }
        if is_cjk_compound(&lower) || is_cjk_bigram(&lower) {
            return self.prefer_exact_cjk_compound_prefix(&lower, query, scored, patterns, out);
        }
        let meant = self.prefer_exact_slot(&lower, fields, scored, false, patterns);
        if self.keep && scored {
            out.push(Shown {
                text: text_of(query),
                fields,
                mark: Mark::Start(lower),
                words: meant.words,
                best: true,
            });
        }
        Plan::Part(Part {
            segments: meant.segments,
            stems: meant.stems,
            idfs: meant.idfs,
            ..self.part(Look::Best, fields, scored)
        })
    }

    #[cold]
    #[inline(never)]
    fn prefer_exact_cjk_compound_prefix(
        &self,
        lower: &str,
        query: &QueryKind,
        scored: bool,
        patterns: &Patterns,
        out: &mut Vec<Shown>,
    ) -> Plan {
        let fields = query.field_mask();
        let toks: Vec<(&str, bool)> = words_with_cont(lower).collect();
        if toks.is_empty() {
            return Plan::Nothing;
        }
        let cjk_cont: Vec<bool> = toks.iter().map(|&(_, c)| c).collect();
        let last_idx = toks.len() - 1;
        let last_tok = toks[last_idx].0;
        if is_cjk_bigram(last_tok) {
            let stems: Vec<String> =
                toks.iter().map(|&(t, _)| self.analyzer.stem_lower(t).into_owned()).collect();
            let part = Part {
                cjk_cont,
                prefer_exact_end: scored,
                ..self.part(Look::Phrase { slop: 0 }, fields, scored)
            };
            let exact_part = self.words(part, stems.clone(), text_of(query), out);
            if toks.len() == 1 && scored {
                let syn_stems: Vec<String> = self
                    .schema
                    .synonyms
                    .stems(lower, self.analyzer)
                    .into_iter()
                    .filter(|s| s != &stems[0])
                    .collect();
                if !syn_stems.is_empty() {
                    let syn_part = self.words(
                        self.part(Look::Best, fields, scored),
                        syn_stems,
                        text_of(query),
                        out,
                    );
                    return group(Vec::new(), vec![exact_part, syn_part], Vec::new(), Vec::new());
                }
            }
            return exact_part;
        }
        let mut slots = Vec::with_capacity(toks.len());
        for &(tok, _) in &toks[..last_idx] {
            let part = self.part(Look::Any, fields, false);
            let stems = vec![self.analyzer.stem_lower(tok).into_owned()];
            let words = self.words(part, stems, String::new(), &mut Vec::new());
            let Plan::Part(Part { segments, stems, idfs, .. }) = words else {
                return Plan::Nothing;
            };
            let words = stems.iter().cloned().zip(idfs.iter().copied());
            let words = words.map(|(stem, idf)| Searched { stem, idf, patterns: 0 });
            let words = Arc::new(words.collect());
            slots.push(Meant { segments, stems, idfs, words });
        }
        let mut last_slot = self.prefer_exact_slot(last_tok, fields, scored, true, patterns);
        if last_slot.segments.iter().all(Vec::is_empty) && last_slot.stems.is_empty() {
            let Some(near_list) = self.similar.and_then(|s| s.get(last_tok)) else {
                return Plan::Nothing;
            };
            let Some(slot) = self.near_slot(last_tok, near_list, scored) else {
                return Plan::Nothing;
            };
            last_slot = slot;
        }
        slots.push(last_slot);
        if self.keep && scored {
            let words = slots.iter().map(|s| Arc::clone(&s.words)).collect();
            let mark = Mark::Phrase { words, slop: 0, cjk_cont: cjk_cont.clone() };
            out.push(Shown {
                text: text_of(query),
                fields,
                mark,
                words: Arc::default(),
                best: true,
            });
        }
        Plan::Part(Part {
            slots,
            cjk_cont,
            ..self.part(Look::CutPhrase { slop: 0 }, fields, scored)
        })
    }

    fn pattern(
        &self,
        asked: Asked,
        query: &QueryKind,
        scored: bool,
        patterns: &Patterns,
        out: &mut Vec<Shown>,
    ) -> Plan {
        let key = (asked, query.field_mask());
        let Some(Meant { segments, stems, idfs, words }) = patterns.get(&key).cloned() else {
            return Plan::Nothing;
        };
        let (asked, fields) = key;
        if self.keep && scored {
            let mark = match asked {
                Asked::Start(start) => Mark::Start(start),
                Asked::Inside(part) => Mark::Inside(part),
                // Only a phrase asks for an end.
                Asked::Typo(..) | Asked::End(_) => Mark::Stems,
            };
            out.push(Shown { text: text_of(query), fields, mark, words, best: true });
        }
        Plan::Part(Part { segments, stems, idfs, ..self.part(Look::Best, fields, scored) })
    }

    /// A phrase whose first or last word is cut.
    fn cut_phrase(
        &self,
        query: &QueryKind,
        scored: bool,
        patterns: &Patterns,
        out: &mut Vec<Shown>,
    ) -> Plan {
        let QueryKind::Phrase { terms, slop, cjk_cont, open_start, open_end, field_mask, .. } =
            query
        else {
            return Plan::Nothing;
        };
        let last = terms.len().saturating_sub(1);
        let mut slots = Vec::with_capacity(terms.len());
        for (i, term) in terms.iter().enumerate() {
            let lower = lowercase(term);
            let asked = if i == 0 && *open_start {
                Asked::End(lower)
            } else if i == last && *open_end {
                Asked::Start(lower)
            } else {
                let part = self.part(Look::Any, *field_mask, false);
                let stems = vec![self.analyzer.stem_owned(term)];
                let words = self.words(part, stems, String::new(), &mut Vec::new());
                let Plan::Part(Part { segments, stems, idfs, .. }) = words else {
                    return Plan::Nothing;
                };
                let words = stems.iter().cloned().zip(idfs.iter().copied());
                let words = words.map(|(stem, idf)| Searched { stem, idf, patterns: 0 });
                let words = Arc::new(words.collect());
                slots.push(Meant { segments, stems, idfs, words });
                continue;
            };
            slots.extend(patterns.get(&(asked, *field_mask)).cloned());
        }
        if slots.is_empty() {
            return Plan::Nothing;
        }
        if self.keep && scored {
            let words = slots.iter().map(|s| Arc::clone(&s.words)).collect();
            let mark = Mark::Phrase { words, slop: *slop, cjk_cont: cjk_cont.clone() };
            let (text, words) = (text_of(query), Arc::default());
            out.push(Shown { text, fields: *field_mask, mark, words, best: true });
        }
        let look = Look::CutPhrase { slop: *slop };
        Plan::Part(Part {
            slots,
            cjk_cont: cjk_cont.clone(),
            ..self.part(look, *field_mask, scored)
        })
    }

    /// Builds a `Meant` slot from a deduplicated list of stems, keeping only stems present in L0
    /// or at least one segment. Returns `None` when none of the stems exist in the index.
    fn meant_from_stems(&self, mut stems: Vec<String>) -> Option<Meant> {
        stems.sort_unstable();
        stems.dedup();
        if stems.is_empty() {
            return None;
        }
        let (mut idfs, found, _) =
            lookup_terms_across_segments(self.segments, self.l0, self.documents, &stems);
        if let Some(counted) = self.counted {
            let mut merged = Vec::with_capacity(stems.len());
            for (stem, local_idf) in stems.iter().zip(&idfs) {
                if counted.has(stem) {
                    merged.push(counted.of(std::slice::from_ref(stem))[0]);
                } else {
                    merged.push(*local_idf);
                }
            }
            idfs = merged;
        } else if let Some(customer) = self.customer {
            idfs = customer_idfs(self.segments, self.l0, self.clock, customer, &stems, |seg, i| {
                found[seg][i]
            });
        }
        let mut any_hit = false;
        let segments: Vec<Vec<ScoredMeta>> = found
            .into_iter()
            .map(|here| {
                let mut metas: Vec<ScoredMeta> = here
                    .into_iter()
                    .zip(&idfs)
                    .filter_map(|(m, &idf)| {
                        m.map(|(tid, meta)| ScoredMeta::with_global_idf(tid, meta, idf))
                    })
                    .collect();
                crate::sort::unstable_by(&mut metas, |a, b| a.tid.cmp(&b.tid));
                any_hit |= !metas.is_empty();
                metas
            })
            .collect();
        let mut mem_stems = Vec::new();
        let mut mem_idfs = Vec::new();
        for (stem, &idf) in stems.iter().zip(&idfs) {
            if self.l0.term_df(stem) > 0 {
                any_hit = true;
                mem_stems.push(stem.clone());
                mem_idfs.push(idf);
            }
        }
        if !any_hit {
            return None;
        }
        let words: Vec<Searched> = stems
            .into_iter()
            .zip(idfs)
            .map(|(stem, idf)| Searched { stem, idf, patterns: 0 })
            .collect();
        Some(Meant {
            segments: Arc::new(segments),
            stems: Arc::new(mem_stems),
            idfs: Arc::new(mem_idfs),
            words: Arc::new(words),
        })
    }

    /// Plans a fuzzy query on a CJK or mixed-script compound (`max_dist` in UTF-8 bytes) using
    /// precomputed cross-index slot stem lists when running under `SeveralIndexes`, or computing
    /// them directly on this index for single-index search.
    #[cold]
    #[inline(never)]
    fn fuzzy_cjk_compound(
        &self,
        term: &str,
        max_dist: u8,
        field_mask: FieldMask,
        query: &QueryKind,
        scored: bool,
        out: &mut Vec<Shown>,
    ) -> Plan {
        let query_text = text_of(query);
        let precomputed = self.counted.and_then(|counted| {
            counted
                .stems
                .fuzzy_compounds
                .iter()
                .find(|fc| {
                    fc.term == term && fc.max_dist == max_dist && fc.field_mask == field_mask
                })
                .map(|fc| fc.parts.as_slice())
        });
        let owned_slots;
        let part_slots: &[Vec<Vec<String>>] = if let Some(slots) = precomputed {
            slots
        } else {
            let sources = [(self.segments, self.l0)];
            owned_slots = compute_fuzzy_compound_slots(
                &sources,
                self.analyzer,
                self.clock,
                term,
                max_dist,
                field_mask,
                &query_text,
            );
            &owned_slots
        };
        if part_slots.is_empty() {
            return Plan::Nothing;
        }

        let mut meant_cache: KeyedMap<Vec<String>, Option<Meant>> = KeyedMap::default();
        let mut get_meant = |stems: &[String]| -> Option<Meant> {
            if let Some(cached) = meant_cache.get(stems) {
                return cached.clone();
            }
            let key = stems.to_vec();
            let built = self.meant_from_stems(key.clone());
            meant_cache.insert(key, built.clone());
            built
        };

        let mut parts: Vec<Plan> = Vec::with_capacity(part_slots.len());
        for slot_keys in part_slots {
            if slot_keys.len() == 1 {
                let Some(meant) = get_meant(&slot_keys[0]) else {
                    continue;
                };
                if self.keep && scored {
                    out.push(Shown {
                        text: query_text.clone(),
                        fields: field_mask,
                        mark: Mark::Stems,
                        words: Arc::clone(&meant.words),
                        best: true,
                    });
                }
                parts.push(Plan::Part(Part {
                    segments: meant.segments,
                    stems: meant.stems,
                    idfs: meant.idfs,
                    ..self.part(Look::Best, field_mask, scored)
                }));
                continue;
            }
            let mut slots: Vec<Meant> = Vec::with_capacity(slot_keys.len());
            let mut all_present = true;
            for sk in slot_keys {
                let Some(meant) = get_meant(sk) else {
                    all_present = false;
                    break;
                };
                slots.push(meant);
            }
            if !all_present {
                continue;
            }
            let mut cjk_cont = vec![true; slots.len()];
            cjk_cont[0] = false;
            if self.keep && scored {
                let words = slots.iter().map(|s| Arc::clone(&s.words)).collect();
                let mark = Mark::Phrase { words, slop: 0, cjk_cont: cjk_cont.clone() };
                out.push(Shown {
                    text: query_text.clone(),
                    fields: field_mask,
                    mark,
                    words: Arc::default(),
                    best: true,
                });
            }
            parts.push(Plan::Part(Part {
                slots,
                cjk_cont,
                ..self.part(Look::CutPhrase { slop: 0 }, field_mask, scored)
            }));
        }

        if parts.is_empty() {
            Plan::Nothing
        } else if parts.len() == 1 {
            parts.pop().unwrap()
        } else {
            group(Vec::new(), parts, Vec::new(), Vec::new())
        }
    }

    fn plan_one(
        &self,
        query: &QueryKind,
        scored: bool,
        patterns: &Patterns,
        out: &mut Vec<Shown>,
    ) -> Plan {
        match query {
            QueryKind::Terms { terms, require_all, field_mask, .. } => {
                let mut groups: Vec<Vec<String>> = Vec::with_capacity(terms.len());
                for term in terms {
                    let lower = lowercase(term);
                    // Excluded words have no synonyms, wherever they stand.
                    groups.push(if scored {
                        self.schema.synonyms.stems(&lower, self.analyzer)
                    } else {
                        vec![self.analyzer.stem_lower(&lower).into_owned()]
                    });
                }
                let near_ones: Vec<Vec<(String, f32)>> = match self.similar {
                    Some(n) if scored => {
                        let of = |t: &String| n.get(&lowercase(t)).cloned().unwrap_or_default();
                        terms.iter().map(of).collect()
                    }
                    _ => Vec::new(),
                };
                if near_ones.iter().any(|n| !n.is_empty()) {
                    let near = |stem: &str, list: &[(String, f32)], out: &mut Vec<Shown>| {
                        self.near_part(stem, list, *field_mask, out)
                    };
                    if *require_all {
                        let mut all = Vec::new();
                        for ((g, list), term) in groups.into_iter().zip(&near_ones).zip(terms) {
                            let first = g[0].clone();
                            let part = self.part(Look::Best, *field_mask, scored);
                            let exact = self.words(part, g, in_fields(*field_mask, term), out);
                            all.push(if list.is_empty() {
                                exact
                            } else {
                                let any = vec![exact, near(&first, list, out)];
                                group(Vec::new(), any, Vec::new(), Vec::new())
                            });
                        }
                        return group(all, Vec::new(), Vec::new(), Vec::new());
                    }
                    let firsts: Vec<String> = groups.iter().map(|g| g[0].clone()).collect();
                    let mut seen = KeyedSet::default();
                    let stems: Vec<String> =
                        groups.into_iter().flatten().filter(|s| seen.insert(s.clone())).collect();
                    let close = self.near && (2..=MAX_BOOSTED_TERMS).contains(&stems.len());
                    let close = close.then_some(PROXIMITY_SHARE);
                    let part = Part { near: close, ..self.part(Look::Any, *field_mask, scored) };
                    let mut any = vec![self.words(part, stems, text_of(query), out)];
                    for (stem, list) in firsts.iter().zip(&near_ones).filter(|(_, l)| !l.is_empty())
                    {
                        any.push(near(stem, list, out));
                    }
                    return group(Vec::new(), any, Vec::new(), Vec::new());
                }
                if *require_all && groups.len() > 1 && groups.iter().any(|g| g.len() > 1) {
                    // Of a word and its synonyms the best counts.
                    let one = |(stems, term): (Vec<String>, &String)| {
                        let text = in_fields(*field_mask, term);
                        self.words(self.part(Look::Best, *field_mask, scored), stems, text, out)
                    };
                    let all = groups.into_iter().zip(terms).map(one).collect();
                    return group(all, Vec::new(), Vec::new(), Vec::new());
                }
                let has_synonyms = groups.iter().any(|g| g.len() > 1);
                let mut seen = KeyedSet::default();
                let stems: Vec<String> =
                    groups.into_iter().flatten().filter(|s| seen.insert(s.clone())).collect();
                let look = if *require_all && terms.len() > 1 { Look::Every } else { Look::Any };
                let is_near = self.near && scored && !has_synonyms;
                let near = is_near && (2..=MAX_BOOSTED_TERMS).contains(&stems.len());
                let near = near.then_some(PROXIMITY_SHARE);
                let part = Part { near, ..self.part(look, *field_mask, scored) };
                self.words(part, stems, text_of(query), out)
            }
            QueryKind::Phrase { open_start, open_end, .. } if *open_start || *open_end => {
                self.cut_phrase(query, scored, patterns, out)
            }
            QueryKind::Phrase { terms, slop, cjk_cont, field_mask, .. } => {
                let stems = terms.iter().map(|t| self.analyzer.stem_owned(t)).collect();
                let part = Part {
                    cjk_cont: cjk_cont.clone(),
                    ..self.part(Look::Phrase { slop: *slop }, *field_mask, scored)
                };
                self.words(part, stems, text_of(query), out)
            }
            QueryKind::Prefix { prefix, prefer_exact: true, .. } => {
                self.prefer_exact_prefix(prefix, query, scored, patterns, out)
            }
            QueryKind::Prefix { prefix, .. } => {
                self.pattern(Asked::Start(lowercase(prefix)), query, scored, patterns, out)
            }
            QueryKind::Infix { needle, .. } => {
                self.pattern(Asked::Inside(lowercase(needle)), query, scored, patterns, out)
            }
            QueryKind::InfixTerms { needles, require_all, field_mask, .. } => {
                let mut seen = KeyedSet::default();
                let mut parts = Vec::new();
                for needle in needles.iter().map(|n| lowercase(n)) {
                    if seen.insert(needle.clone()) {
                        if needle.is_empty() {
                            parts.push(Plan::Nothing);
                        } else if needle.len() < 2 {
                            let stem = self.analyzer.stem_lower(&needle).into_owned();
                            let part = self.part(Look::Best, *field_mask, scored);
                            let text = in_fields(*field_mask, &needle);
                            parts.push(self.words(part, vec![stem], text, out));
                        } else {
                            let (field_mask, highlight) = (*field_mask, false);
                            let one = QueryKind::Infix { needle, field_mask, highlight };
                            parts.push(self.plan_one(&one, scored, patterns, out));
                        }
                    }
                }
                if *require_all {
                    group(parts, Vec::new(), Vec::new(), Vec::new())
                } else {
                    group(Vec::new(), parts, Vec::new(), Vec::new())
                }
            }
            QueryKind::Fuzzy { term, max_dist, field_mask, .. }
                if needs_cjk_fuzzy_plan(term, *max_dist) =>
            {
                self.fuzzy_cjk_compound(term, *max_dist, *field_mask, query, scored, out)
            }
            QueryKind::Fuzzy { term, max_dist, .. } => {
                self.pattern(Asked::Typo(lowercase(term), *max_dist), query, scored, patterns, out)
            }
            QueryKind::MatchAll => Plan::Everything,
            QueryKind::Combined { all, any, none, prefer, .. } => {
                let mut each = |list: &[QueryKind], scored| -> Vec<Plan> {
                    list.iter().map(|q| self.plan_one(q, scored, patterns, out)).collect()
                };
                let (all, any) = (each(all, scored), each(any, scored));
                // What only raises a document says nothing in a part that is left out.
                let prefer = if scored { each(prefer, scored) } else { Vec::new() };
                if all.is_empty() && any.is_empty() {
                    return group(vec![Plan::Everything], any, each(none, false), prefer);
                }
                group(all, any, each(none, false), prefer)
            }
        }
    }
}

/// `any` has parts of which one must match, so it is not a group of nothing when it is empty.
fn group(all: Vec<Plan>, any: Vec<Plan>, none: Vec<Plan>, prefer: Vec<Plan>) -> Plan {
    if all.is_empty() && any.is_empty() {
        return Plan::Nothing;
    }
    Plan::Group { all, any, none, prefer }
}

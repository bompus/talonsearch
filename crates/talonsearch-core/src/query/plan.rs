//! Looks up what a combined search asks for: each part of its tree with the words that it stands for,
//! where they are and how much they count.

use super::cursor::ScoredMeta;
use super::expand::{expand_everywhere, expand_weighed, Lookup, Pattern, Searched};
use super::many::Weights;
use super::parts::{Mark, Shown};
use super::scorers::{MAX_BOOSTED_TERMS, PROXIMITY_SHARE};
use super::{customer_idfs, customer_idfs_and_present, lookup_terms_across_segments};
use crate::analyzer::{
    byte_edits_bounded, cjk_cluster_len, is_cjk_compound, lowercase, words_with_cont, Analyzer,
};
use crate::clock::{Clock, Ticks};
use crate::combined::{in_fields, is_cjk_bigram, text_of};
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
        QueryKind::Prefix { prefix, .. } => out.push((Asked::Start(lowercase(prefix)), fields)),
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
        QueryKind::Fuzzy { term, max_dist, .. } => {
            let lower = lowercase(term);
            let d = (*max_dist).min(2);
            if is_cjk_compound(&lower) && d > 0 && (d == 1 || lower.len() <= 63) {
                for (tok, _) in words_with_cont(&lower) {
                    out.push((Asked::Typo(tok.to_owned(), d), fields));
                }
            } else {
                out.push((Asked::Typo(lower, *max_dist), fields));
            }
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

/// Whether `query` contains a fuzzy CJK compound that needs candidate stem strings during planning.
fn has_fuzzy_cjk_compound(query: &QueryKind) -> bool {
    match query {
        QueryKind::Fuzzy { term, max_dist, .. } => *max_dist > 0 && is_cjk_compound(term),
        QueryKind::Combined { all, any, none, prefer, .. } => {
            all.iter().chain(any).chain(none).chain(prefer).any(has_fuzzy_cjk_compound)
        }
        _ => false,
    }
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
            out.extend(schema.synonyms.stems(&lowercase(prefix), analyzer));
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
        let keep_words = self.keep || has_fuzzy_cjk_compound(query);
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
                        keep_words,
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
                    let words = if let Some(counted) = self.counted.filter(|_| keep_words) {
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

    /// A trailing prefix term that still includes the exact stem (and synonyms) at full weight,
    /// discounting prefix-only stems below it when any exact stem exists in the index.
    fn prefer_exact_prefix(
        &self,
        prefix: &str,
        query: &QueryKind,
        scored: bool,
        patterns: &Patterns,
        out: &mut Vec<Shown>,
    ) -> Plan {
        /// Leaves so little on prefix-only stems that exact/stemmed matches rank ahead of them.
        const PREFIX_FALLBACK: f32 = 0.01;
        let fields = query.field_mask();
        let lower = lowercase(prefix);
        if lower.is_empty() {
            return self.pattern(Asked::Start(lower), query, scored, patterns, out);
        }
        let meant = patterns.get(&(Asked::Start(lower.clone()), fields));
        let mut exact_stems: Vec<String> = if scored {
            self.schema.synonyms.stems(&lower, self.analyzer)
        } else {
            vec![self.analyzer.stem_lower(&lower).into_owned()]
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

        if self.keep && scored {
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
            out.push(Shown {
                text: text_of(query),
                fields,
                mark: Mark::Start(lower),
                words: Arc::new(words),
                best: true,
            });
        }

        Plan::Part(Part {
            segments: Arc::new(segments),
            stems: Arc::new(mem_stems),
            idfs: Arc::new(mem_idfs),
            ..self.part(Look::Best, fields, scored)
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

    /// Plans a fuzzy query on a CJK or mixed-script compound (`max_dist` in UTF-8 bytes) by
    /// assembling overlapping candidate token chains from each slot's fuzzy matches and checking
    /// the reconstructed spelling with `byte_edits_bounded`.
    #[cold]
    #[inline(never)]
    #[expect(clippy::too_many_arguments, reason = "internal fuzzy compound planner")]
    fn fuzzy_cjk_compound(
        &self,
        term: &str,
        max_dist: u8,
        field_mask: FieldMask,
        query: &QueryKind,
        scored: bool,
        patterns: &Patterns,
        out: &mut Vec<Shown>,
    ) -> Plan {
        const MAX_DFS_STEPS: usize = 8_192;
        const MAX_PHRASES: usize = 64;

        enum Slot<'a> {
            All(Vec<&'a str>),
            ByFirst(KeyedMap<&'a str, Vec<&'a str>>),
        }

        #[expect(clippy::too_many_arguments, reason = "bounded recursive DFS over compound slots")]
        fn dfs<'a>(
            depth: usize,
            slots: &[Slot<'a>],
            is_overlap: &[bool],
            target_a: &[u8],
            target_b: &[u8],
            d: u8,
            max_cand_len: usize,
            ticks: &Ticks<'_>,
            steps: &mut usize,
            path: &mut Vec<&'a str>,
            cand: &mut String,
            matched: &mut Vec<(u8, Vec<String>)>,
        ) {
            if *steps >= MAX_DFS_STEPS || matched.len() >= MAX_PHRASES * 4 {
                return;
            }
            if depth == slots.len() {
                let dist_a = byte_edits_bounded(target_a, cand.as_bytes(), d);
                let dist_b = if target_b == target_a {
                    None
                } else {
                    byte_edits_bounded(target_b, cand.as_bytes(), d)
                };
                let best = match (dist_a, dist_b) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                if let Some(dist) = best {
                    matched.push((dist, path.iter().map(|s| (*s).to_owned()).collect()));
                }
                return;
            }
            let choices: &[&str] = match &slots[depth] {
                Slot::All(list) => list.as_slice(),
                Slot::ByFirst(map) => {
                    let prev = path[depth - 1];
                    let prev_c1 = cjk_cluster_len(prev);
                    let prev_c2 = &prev[prev_c1..];
                    map.get(prev_c2).map_or(&[], Vec::as_slice)
                }
            };
            for &stem in choices {
                *steps += 1;
                ticks.tick(1);
                if *steps > MAX_DFS_STEPS {
                    return;
                }
                let prev_len = cand.len();
                let piece = if is_overlap[depth] {
                    let c1 = cjk_cluster_len(stem);
                    &stem[c1..]
                } else {
                    stem
                };
                if prev_len + piece.len() <= max_cand_len {
                    cand.push_str(piece);
                    path.push(stem);
                    dfs(
                        depth + 1,
                        slots,
                        is_overlap,
                        target_a,
                        target_b,
                        d,
                        max_cand_len,
                        ticks,
                        steps,
                        path,
                        cand,
                        matched,
                    );
                    path.pop();
                    cand.truncate(prev_len);
                }
            }
        }

        let lower = lowercase(term);
        let toks: Vec<(&str, bool)> = words_with_cont(&lower).collect();
        if toks.is_empty() {
            return Plan::Nothing;
        }
        let cjk_cont: Vec<bool> = toks.iter().map(|&(_, c)| c).collect();
        let cjk_cont_vec = if cjk_cont.iter().any(|&c| c) { cjk_cont.clone() } else { Vec::new() };
        let d = max_dist.min(2);
        if d == 0 || (d == 2 && lower.len() > 63) {
            let stems =
                toks.iter().map(|&(t, _)| self.analyzer.stem_lower(t).into_owned()).collect();
            let part = Part {
                cjk_cont: cjk_cont_vec,
                ..self.part(Look::Phrase { slop: 0 }, field_mask, scored)
            };
            return self.words(part, stems, text_of(query), out);
        }

        let n = toks.len();
        let mut is_overlap = vec![false; n];
        for i in 1..n {
            is_overlap[i] = cjk_cont[i] && is_cjk_bigram(toks[i - 1].0) && is_cjk_bigram(toks[i].0);
        }

        let mut stemmed_target = String::with_capacity(lower.len());
        for (i, &(tok, _)) in toks.iter().enumerate() {
            let stem = self.analyzer.stem_lower(tok);
            if is_overlap[i] && is_cjk_bigram(&stem) {
                let c1 = cjk_cluster_len(&stem);
                stemmed_target.push_str(&stem[c1..]);
            } else {
                stemmed_target.push_str(&stem);
            }
        }

        let mut slots: Vec<Slot<'_>> = Vec::with_capacity(n);
        for (i, &(tok, _)) in toks.iter().enumerate() {
            let key = (Asked::Typo(tok.to_owned(), d), field_mask);
            let Some(meant) = patterns.get(&key) else {
                return Plan::Nothing;
            };
            let need_bigram = is_overlap[i] || (i + 1 < n && is_overlap[i + 1]);
            let mut cands: Vec<&str> = Vec::new();
            let mut seen: KeyedSet<&str> = KeyedSet::default();
            for w in meant.words.iter() {
                let s = w.stem.as_str();
                if (!need_bigram || is_cjk_bigram(s)) && seen.insert(s) {
                    cands.push(s);
                }
            }
            for s in meant.stems.iter() {
                let s = s.as_str();
                if (!need_bigram || is_cjk_bigram(s)) && seen.insert(s) {
                    cands.push(s);
                }
            }
            if cands.is_empty() {
                return Plan::Nothing;
            }
            if is_overlap[i] {
                let mut by_first: KeyedMap<&str, Vec<&str>> = KeyedMap::default();
                for s in cands {
                    let c1 = cjk_cluster_len(s);
                    by_first.entry(&s[..c1]).or_default().push(s);
                }
                slots.push(Slot::ByFirst(by_first));
            } else {
                slots.push(Slot::All(cands));
            }
        }

        let target_a = lower.as_bytes();
        let target_b = stemmed_target.as_bytes();
        let max_cand_len = target_a.len().max(target_b.len()) + usize::from(d);
        let ticks = Ticks::new(self.clock);
        let mut steps = 0usize;
        let mut path: Vec<&str> = Vec::with_capacity(n);
        let mut cand = String::with_capacity(max_cand_len + 8);
        let mut matched: Vec<(u8, Vec<String>)> = Vec::new();

        dfs(
            0,
            &slots,
            &is_overlap,
            target_a,
            target_b,
            d,
            max_cand_len,
            &ticks,
            &mut steps,
            &mut path,
            &mut cand,
            &mut matched,
        );

        if matched.is_empty() {
            return Plan::Nothing;
        }
        matched.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        matched.dedup_by(|a, b| a.1 == b.1);
        matched.truncate(MAX_PHRASES);

        let mut parts = Vec::with_capacity(matched.len());
        for (_, stems) in matched {
            let part = Part {
                cjk_cont: cjk_cont_vec.clone(),
                ..self.part(Look::Phrase { slop: 0 }, field_mask, scored)
            };
            let built = self.words(part, stems, text_of(query), out);
            if !matches!(built, Plan::Nothing) {
                parts.push(built);
            }
        }
        if parts.len() == 1 {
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
            QueryKind::Fuzzy { term, max_dist, field_mask, .. } if is_cjk_compound(term) => {
                self.fuzzy_cjk_compound(term, *max_dist, *field_mask, query, scored, patterns, out)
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

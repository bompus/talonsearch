//! Looks up what a combined search asks for: each part of its tree with the words that it stands for,
//! where they are and how much they count.

use super::cursor::ScoredMeta;
use super::expand::{expand_everywhere, Pattern, Searched};
use super::parts::{Mark, Shown};
use super::scorers::{MAX_BOOSTED_TERMS, PROXIMITY_SHARE};
use super::{customer_idfs, lookup_terms_across_segments};
use crate::analyzer::{lowercase, Analyzer};
use crate::combined::{in_fields, text_of};
use crate::doc::{FieldMask, FieldWeights, QueryKind};
use crate::memtable::L0Memtable;
use crate::schema::IndexSchema;
use crate::segment::MmapSegment;
use rustc_hash::FxHashSet;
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
    /// For each segment the words that it has. Empty when the part matches nothing there.
    pub(super) segments: Vec<Vec<ScoredMeta>>,
    /// The words and how much each counts, to look them up in memory.
    pub(super) stems: Vec<String>,
    pub(super) idfs: Vec<f32>,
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
    pub(super) schema: &'a IndexSchema,
    pub(super) analyzer: Analyzer,
    pub(super) documents: u32,
    pub(super) customer: Option<u32>,
    pub(super) weights: Option<FieldWeights>,
    /// Whether words that stand close together raise a document.
    pub(super) near: bool,
    /// Also gives the words of each pattern, for snippets and explanations.
    pub(super) keep: bool,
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
        self.plan_one(query, true, out)
    }

    fn part(&self, look: Look, fields: FieldMask, scored: bool) -> Part {
        Part {
            look,
            fields,
            weights: self.weights.map(FieldWeights::sanitized).filter(|_| scored),
            scored,
            near: None,
            segments: Vec::new(),
            stems: Vec::new(),
            idfs: Vec::new(),
        }
    }

    fn words(&self, part: Part, stems: Vec<String>, text: String, out: &mut Vec<Shown>) -> Plan {
        if stems.is_empty() {
            return Plan::Nothing;
        }
        let (mut idfs, found, _) =
            lookup_terms_across_segments(self.segments, self.l0, self.documents, &stems);
        if let Some(customer) = self.customer {
            idfs = customer_idfs(self.segments, self.l0, customer, &stems, |seg, i| found[seg][i]);
        }
        if self.keep && part.scored {
            let words = stems.iter().cloned().zip(idfs.iter().copied());
            let words = words.map(|(stem, idf)| Searched { stem, idf, patterns: 0 }).collect();
            let mark = if let Look::Phrase { slop } = part.look {
                Mark::Phrase { stems: stems.clone(), slop }
            } else {
                Mark::Stems
            };
            out.push(Shown { text, fields: part.fields, mark, words });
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
        Plan::Part(Part { near, segments: segments.collect(), stems, idfs, ..part })
    }

    fn pattern(
        &self,
        pattern: Pattern<'_>,
        query: &QueryKind,
        fields: FieldMask,
        scored: bool,
        out: &mut Vec<Shown>,
    ) -> Plan {
        let keep = self.keep && scored;
        let found = expand_everywhere(
            self.segments,
            self.l0,
            &[pattern],
            fields,
            self.documents,
            self.customer,
            keep,
        );
        if keep {
            let mark = match pattern {
                Pattern::Prefix(start) => Mark::Start(start.to_owned()),
                Pattern::Parts(parts) => Mark::Inside(parts.concat()),
                Pattern::Typo { .. } => Mark::Stems,
            };
            out.push(Shown { text: text_of(query), fields, mark, words: found.stems });
        }
        let first = |mut of: Vec<Vec<ScoredMeta>>| of.pop().unwrap_or_default();
        Plan::Part(Part {
            segments: found.segments.into_iter().map(first).collect(),
            stems: found.memory_stems,
            idfs: found.memory_idfs,
            ..self.part(Look::Best, fields, scored)
        })
    }

    fn plan_one(&self, query: &QueryKind, scored: bool, out: &mut Vec<Shown>) -> Plan {
        let part_of = |needle: &String, out: &mut Vec<Shown>, fields| {
            let needle = lowercase(needle);
            let one =
                QueryKind::Infix { needle: needle.clone(), field_mask: fields, highlight: false };
            let parts = Pattern::Parts(std::slice::from_ref(&needle));
            self.pattern(parts, &one, fields, scored, out)
        };
        match query {
            QueryKind::Terms { terms, require_all, field_mask, .. } => {
                let mut groups: Vec<Vec<String>> = Vec::with_capacity(terms.len());
                for term in terms {
                    let lower = lowercase(term);
                    // Excluded words have no synonyms, wherever they stand.
                    let words = if scored && !self.schema.synonyms.is_empty() {
                        self.schema.expand_synonyms(&lower)
                    } else {
                        vec![lower]
                    };
                    let mut group = Vec::with_capacity(words.len());
                    for word in words {
                        let stem = self.analyzer.stem_lower(&word).into_owned();
                        if !group.contains(&stem) {
                            group.push(stem);
                        }
                    }
                    groups.push(group);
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
                let mut seen = FxHashSet::default();
                let stems: Vec<String> =
                    groups.into_iter().flatten().filter(|s| seen.insert(s.clone())).collect();
                let look = if *require_all && terms.len() > 1 { Look::Every } else { Look::Any };
                let is_near = self.near && scored && !has_synonyms;
                let near = is_near && (2..=MAX_BOOSTED_TERMS).contains(&stems.len());
                let near = near.then_some(PROXIMITY_SHARE);
                let part = Part { near, ..self.part(look, *field_mask, scored) };
                self.words(part, stems, text_of(query), out)
            }
            QueryKind::Phrase { terms, slop, field_mask, .. } => {
                let stems = terms.iter().map(|t| self.analyzer.stem_owned(t)).collect();
                let part = self.part(Look::Phrase { slop: *slop }, *field_mask, scored);
                self.words(part, stems, text_of(query), out)
            }
            QueryKind::Prefix { prefix, field_mask, .. } => {
                self.pattern(Pattern::Prefix(&lowercase(prefix)), query, *field_mask, scored, out)
            }
            QueryKind::Infix { needle, field_mask, .. } => part_of(needle, out, *field_mask),
            QueryKind::InfixTerms { needles, require_all, field_mask, .. } => {
                let mut seen = FxHashSet::default();
                let different = needles.iter().filter(|n| seen.insert(lowercase(n)));
                let parts = different.map(|n| part_of(n, out, *field_mask)).collect();
                if *require_all {
                    group(parts, Vec::new(), Vec::new(), Vec::new())
                } else {
                    group(Vec::new(), parts, Vec::new(), Vec::new())
                }
            }
            QueryKind::Fuzzy { term, max_dist, field_mask, .. } => {
                let word = &lowercase(term);
                let typo = Pattern::Typo { word, max_dist: *max_dist, analyzer: self.analyzer };
                self.pattern(typo, query, *field_mask, scored, out)
            }
            QueryKind::MatchAll => Plan::Everything,
            QueryKind::Combined { all, any, none, prefer, .. } => {
                let mut each = |list: &[QueryKind], scored| -> Vec<Plan> {
                    list.iter().map(|q| self.plan_one(q, scored, out)).collect()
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

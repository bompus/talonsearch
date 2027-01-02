//! Combined searches against a plain evaluation: which documents match is read from their texts, one
//! by one, and a score is the sum of those that each part has as a search of its own.

use crate::analyzer::{damerau_levenshtein_bounded, lowercase, Analyzer};
use crate::codec::{from_whole_score, whole_score};
use crate::combined::simpler_phrase;
use crate::doc::{
    CompleteRequest, DocInput, FieldMask, FieldWeights, FilterSpec, IdFilter, ParsedSearchRequest,
    QueryKind, SearchRequest, SearchResponse, SortBy,
};
use crate::memtable::canonical_key;
use crate::parser::parse_query;
use crate::schema::{IndexSchema, StemmerMode};
use crate::{SimilarWords, TalonEngine};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

const WORDS: [&str; 24] = [
    "red", "mug", "mugs", "policy", "policies", "paid", "leave", "leaving", "health", "healthy",
    "care", "careful", "nurse", "nursing", "union", "draft", "ab", "abc", "bcd", "handbook",
    "handbok", "über", "lamp", "lantern",
];

/// Each is in one document, so its list has a single entry and lies before most filters.
const RARE: [&str; 12] =
    ["xba", "xbo", "xda", "xdo", "xfa", "xfo", "xga", "xgo", "xka", "xko", "xma", "xmo"];

fn all_words() -> impl Iterator<Item = &'static str> {
    WORDS.into_iter().chain(RARE)
}

pub(super) struct Random(pub(super) u64);

impl Random {
    pub(super) fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 8) as usize % n
    }

    pub(super) fn one<T: Clone>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())].clone()
    }

    /// A word, the first ones far more often.
    fn word(&mut self) -> String {
        let n = self.below(WORDS.len()).min(self.below(WORDS.len()));
        WORDS[(n * 7) % WORDS.len()].to_owned()
    }

    fn words(&mut self, most: usize) -> Vec<String> {
        (0..=self.below(most)).map(|_| self.word()).collect()
    }

    pub(super) fn doc(&mut self, id: u64) -> DocInput {
        DocInput {
            id,
            tenant_id: self.below(3) as u32,
            status: self.one(&["", "live", "old"]).to_owned(),
            category: self.one(&["", "a", "b"]).to_owned(),
            year: 2020 + self.below(4) as u32,
            title: self.words(3).join(" "),
            code: if self.below(3) == 0 { self.word() } else { String::new() },
            body: self.words(12).join(" "),
            ..DocInput::default()
        }
    }

    pub(super) fn part(&mut self) -> QueryKind {
        let field_mask = self.one(&[
            FieldMask::All,
            FieldMask::All,
            FieldMask::All,
            FieldMask::TitleAndCode,
            FieldMask::Title,
            FieldMask::Code,
            FieldMask::Body,
        ]);
        let highlight = false;
        match self.below(10) {
            0..=2 => {
                let require_all = self.below(3) == 0;
                let mut terms = self.words(3);
                match self.below(12) {
                    0 => terms.clear(),
                    1 => terms.extend_from_within(..),
                    _ => {}
                }
                QueryKind::Terms { terms, require_all, field_mask, highlight }
            }
            3 => QueryKind::Terms {
                terms: vec![self.word()],
                require_all: false,
                field_mask,
                highlight,
            },
            4 | 5 => {
                let slop = self.one(&[0, 0, 1, 3]);
                let (mut terms, cut) = (self.words(3), self.below(2) == 0);
                let (open_start, open_end) = (cut && self.below(3) > 0, cut && self.below(3) > 0);
                if self.below(4) == 0 {
                    let word = self.word();
                    terms = vec![word; 2 + self.below(3)];
                }
                if cut && self.below(3) == 0 {
                    terms =
                        vec!["leave".to_owned(), self.one(&["leave", "mug", "care"]).to_owned()];
                }
                let last = terms.len() - 1;
                if open_start {
                    terms[0] = self.one(&["ave", "e", "s", "licy", "bc", "ern"]).to_owned();
                }
                if open_end {
                    terms[last] = self.one(&["mu", "h", "nurs", "ü", "le", "car"]).to_owned();
                }
                QueryKind::Phrase {
                    terms,
                    slop,
                    cjk_cont: Vec::new(),
                    open_start,
                    open_end,
                    field_mask,
                    highlight,
                }
            }
            6 => {
                let prefix =
                    self.one(&["mu", "polic", "he", "h", "nurs", "ü", "zz", "x", "x"]).to_owned();
                QueryKind::Prefix { prefix, field_mask, highlight, prefer_exact: false }
            }
            7 => {
                let needle = self.one(&["ea", "ab", "ic", "nd", "zz", "b", "e"]).to_owned();
                QueryKind::Infix { needle, field_mask, highlight }
            }
            8 => {
                let needles = (0..=self.below(3))
                    .map(|_| self.one(&["ea", "AB", "ab", "ic", "nd", "zz"]).to_owned());
                QueryKind::InfixTerms {
                    needles: needles.collect(),
                    require_all: self.below(2) == 0,
                    field_mask,
                    highlight,
                }
            }
            _ => {
                let term = self.one(&["handbok", "polici", "mug", "healty"]).to_owned();
                let max_dist = self.one(&[1, 2]);
                QueryKind::Fuzzy { term, max_dist, field_mask, highlight }
            }
        }
    }

    fn tree(&mut self, depth: usize) -> QueryKind {
        if depth > 0 && self.below(5) > 0 {
            return if self.below(20) == 0 { QueryKind::MatchAll } else { self.part() };
        }
        loop {
            let mut list = |most| -> Vec<QueryKind> {
                (0..self.below(most)).map(|_| self.tree(depth + 1)).collect()
            };
            let (all, any, none, prefer) = (list(3), list(4), list(2), list(3));
            if [&all, &any, &none, &prefer].iter().any(|l| !l.is_empty()) {
                return QueryKind::Combined { all, any, none, prefer, highlight: false };
            }
        }
    }

    pub(super) fn request(&mut self) -> SearchRequest {
        let filter = match self.below(8) {
            0 => FilterSpec { tenant_id: Some(1), ..FilterSpec::default() },
            1 => FilterSpec { exclude_statuses: Some(vec!["old".into()]), ..FilterSpec::default() },
            2 => FilterSpec {
                statuses: Some(vec!["live".into()]),
                year_min: Some(2021),
                ..FilterSpec::default()
            },
            3 => FilterSpec { tenant_ids: Some(vec![0, 2]), ..FilterSpec::default() },
            // Its documents come last.
            4 => FilterSpec { tenant_id: Some(2), ..FilterSpec::default() },
            _ => FilterSpec::default(),
        };
        let weights = [
            FieldWeights { title: 1.0, code: 0.0, body: 2.0, heading: 0.0 },
            FieldWeights { title: 5.0, code: 1.0, body: 0.0, heading: 2.0 },
            FieldWeights { title: 0.0, code: 0.0, body: 1.0, heading: 0.0 },
        ];
        let sorts = [SortBy::YearDesc, SortBy::YearAsc, SortBy::IdAsc, SortBy::IdDesc];
        let mut query = self.tree(0);
        // The rare words with documents that come after them.
        let only_last = filter.tenant_id == Some(2);
        if only_last && self.below(2) == 0 {
            let start = QueryKind::Prefix {
                prefix: "x".to_owned(),
                field_mask: FieldMask::All,
                highlight: false,
                prefer_exact: false,
            };
            query = QueryKind::Combined {
                all: vec![],
                any: vec![start, self.part(), self.part()],
                none: vec![],
                prefer: vec![query],
                highlight: false,
            };
        }
        SearchRequest {
            query,
            filter,
            exclude_terms: if self.below(6) == 0 { vec![self.word()] } else { Vec::new() },
            field_weights: (self.below(4) == 0).then(|| self.one(&weights)),
            sort_by: if self.below(5) == 0 { self.one(&sorts) } else { SortBy::Relevance },
            offset: self.one(&[0, 0, 0, 3]),
            limit: self.one(&[1, 5, 20, 1000]),
            enable_proximity_boost: self.below(3) > 0,
            ..SearchRequest::default()
        }
    }
}

fn phrase_of(terms: Vec<String>) -> QueryKind {
    QueryKind::Phrase {
        terms,
        slop: 0,
        cjk_cont: Vec::new(),
        open_start: false,
        open_end: false,
        field_mask: FieldMask::All,
        highlight: false,
    }
}

fn has_phrase(text: &[String], slots: &[FxHashSet<String>], slop: u32) -> bool {
    (0..text.len()).filter(|&at| slots[0].contains(&text[at])).any(|first| {
        let mut at = Some(first);
        for slot in &slots[1..] {
            let from = at.map_or(text.len(), |at| at + 1);
            at = (from..text.len()).find(|&i| slot.contains(&text[i]));
        }
        at.is_some_and(|at| at <= first + slots.len() - 1 + slop as usize)
    })
}

/// How many were made, for their names.
static WORLDS: AtomicUsize = AtomicUsize::new(0);

pub(super) struct World {
    pub(super) dir: std::path::PathBuf,
    pub(super) engine: TalonEngine,
    docs: BTreeMap<u64, DocInput>,
    synonyms: bool,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl World {
    /// `segments` and then some documents in memory, a few of which replace others.
    pub(super) fn new(
        seed: u64,
        stemmer: StemmerMode,
        segments: usize,
        each: u64,
        in_memory: u64,
    ) -> Self {
        let random = &mut Random(seed);
        // Two can have the same documents.
        let name = [std::process::id() as usize, WORLDS.fetch_add(1, Relaxed)];
        let dir = std::env::temp_dir().join(format!("talon_combined_{}_{}", name[0], name[1]));
        let _ = std::fs::remove_dir_all(&dir);
        let synonyms = seed % 2 == 0;
        let mut schema = IndexSchema { language: stemmer, ..IndexSchema::default() };
        if synonyms {
            schema.synonyms = vec![vec!["lamp".into(), "lantern".into()]].into();
        }
        let engine = TalonEngine::create_empty(&dir, schema).unwrap();
        let mut docs = BTreeMap::new();
        let mut write = |new: Vec<DocInput>| {
            engine.upsert_batch_live(new.clone()).unwrap();
            docs.extend(new.into_iter().map(|d| (d.id, d)));
        };
        // A pattern finds a stem in every document once a word of it is in one. This one has all.
        let all = WORDS.join(" ");
        let every = |id| DocInput {
            id,
            title: all.clone(),
            code: all.clone(),
            body: all.clone(),
            ..DocInput::default()
        };
        write(vec![every(0)]);
        for n in 0..segments as u64 {
            let ids = (1..each).map(|i| (i * 7 + n) * segments as u64 + n + 1);
            let mut new: Vec<DocInput> = ids.map(|id| random.doc(id)).collect();
            if n == 0 {
                for word in RARE {
                    let at = random.below(new.len());
                    new[at].body += " ";
                    new[at].body += word;
                }
            }
            write(new);
            engine.flush_l0(1).unwrap();
        }
        if in_memory > 0 {
            write((0..in_memory).map(|i| random.doc(i * 5 + 1)).collect());
            let gone: Vec<u64> = (0..each / 5).map(|i| i * 9 + 1).collect();
            engine.delete_batch_live(&gone).unwrap();
            docs.retain(|id, _| !gone.contains(id));
        }
        Self { dir, engine, docs, synonyms }
    }

    fn analyzer(&self) -> Analyzer {
        Analyzer::new(self.engine.schema().language)
    }

    /// The stems that one word of a search stands for.
    fn stems(&self, word: &str, positive: bool) -> FxHashSet<String> {
        let mut words = vec![word];
        if self.synonyms && positive && ["lamp", "lantern"].contains(&word) {
            words = vec!["lamp", "lantern"];
        }
        words.into_iter().map(|w| self.analyzer().stem_owned(w)).collect()
    }

    fn pattern(&self, wanted: impl Fn(&str) -> bool) -> FxHashSet<String> {
        all_words()
            .filter(|w| wanted(&lowercase(w)))
            .map(|w| self.analyzer().stem_owned(w))
            .collect()
    }

    /// The lists of stems of which a document must have one each, for all but phrases.
    fn groups(&self, part: &QueryKind, positive: bool) -> (Vec<FxHashSet<String>>, bool) {
        let infix = |needle: &String| {
            let needle = lowercase(needle);
            self.pattern(|w| needle.len() >= 2 && w.contains(&needle))
        };
        match part {
            QueryKind::Terms { terms, require_all, .. } => {
                (terms.iter().map(|t| self.stems(t, positive)).collect(), *require_all)
            }
            QueryKind::Prefix { prefix, .. } => {
                (vec![self.pattern(|w| w.starts_with(&lowercase(prefix)))], true)
            }
            QueryKind::Infix { needle, .. } => (vec![infix(needle)], true),
            QueryKind::InfixTerms { needles, require_all, .. } => {
                (needles.iter().map(infix).collect(), *require_all)
            }
            QueryKind::Fuzzy { term, max_dist, .. } => {
                let near =
                    |w: &str| damerau_levenshtein_bounded(&lowercase(term), w, *max_dist).is_some();
                let mut stems = self.pattern(near);
                stems.insert(self.analyzer().stem_owned(term));
                (vec![stems], true)
            }
            _ => unreachable!("{part:?}"),
        }
    }

    fn matches(
        &self,
        query: &QueryKind,
        doc: &DocInput,
        weights: Option<FieldWeights>,
        positive: bool,
    ) -> bool {
        let is = |q: &QueryKind| self.matches(q, doc, weights, positive);
        let weights = weights.filter(|_| positive).map(|w| [w.title, w.code, w.body]);
        let fields = [&doc.title, &doc.code, &doc.body].map(|text| {
            text.split_whitespace().map(|w| self.analyzer().stem_owned(w)).collect::<Vec<_>>()
        });
        let counts = |field: usize| weights.is_none_or(|w| w[field] > 0.0);
        match query {
            QueryKind::MatchAll => true,
            QueryKind::Combined { all, any, none, .. } => {
                all.iter().all(is)
                    && (any.is_empty() || any.iter().any(is))
                    && !none.iter().any(|q| self.matches(q, doc, None, false))
            }
            // One word that is cut at its end is a pattern, and is looked for as one.
            QueryKind::Phrase { terms, open_start, open_end: true, field_mask, .. }
                if terms.len() == 1 =>
            {
                let (word, field_mask, highlight) = (terms[0].clone(), *field_mask, false);
                is(&if *open_start {
                    QueryKind::Infix { needle: word, field_mask, highlight }
                } else {
                    QueryKind::Prefix { prefix: word, field_mask, highlight, prefer_exact: false }
                })
            }
            QueryKind::Phrase { slop, field_mask, .. } => {
                let slots = self.slots(query);
                (0..3)
                    .filter(|&f| field_mask.has(f as u32) && counts(f))
                    .any(|f| has_phrase(&fields[f], &slots, *slop))
            }
            part => {
                let mask = part.field_mask();
                let (groups, each) = self.groups(part, positive);
                let has = |stems: &FxHashSet<String>| {
                    stems.iter().any(|stem| {
                        let at = |f: &usize| fields[*f].contains(stem);
                        (0..3).filter(|&f| mask.has(f as u32)).any(|f| at(&f))
                            && (0..3).filter(at).any(counts)
                    })
                };
                !groups.is_empty()
                    && if each { groups.iter().all(has) } else { groups.iter().any(has) }
            }
        }
    }

    /// For each place of a phrase the stems that fit there.
    fn slots(&self, phrase: &QueryKind) -> Vec<FxHashSet<String>> {
        let QueryKind::Phrase { terms, open_start, open_end, .. } = phrase else { unreachable!() };
        let slot = |(i, term): (usize, &String)| {
            let term = &lowercase(term);
            let (start, end) = (*open_start && i == 0, *open_end && i + 1 == terms.len());
            match (start, end) {
                (false, false) => [self.analyzer().stem_owned(term)].into_iter().collect(),
                (true, true) => self.pattern(|w| term.len() > 1 && w.contains(term.as_str())),
                (true, false) => self.pattern(|w| w.ends_with(term.as_str())),
                (false, true) => self.pattern(|w| w.starts_with(term.as_str())),
            }
        };
        terms.iter().enumerate().map(slot).collect()
    }

    /// The best word of each place counts, of those in a field that counts, and 2.5 times in the title.
    fn cut_phrase_scores(&self, phrase: &QueryKind, req: &SearchRequest) -> FxHashMap<u64, f32> {
        let slots = self.slots(phrase);
        let QueryKind::Phrase { slop, field_mask, .. } = phrase else { unreachable!() };
        let weights = req.field_weights.map(|w| [w.title, w.code, w.body]);
        let counts = |f: usize| field_mask.has(f as u32) && weights.is_none_or(|w| w[f] > 0.0);
        let stems_of = |doc: &DocInput| {
            [&doc.title, &doc.code, &doc.body].map(|text| {
                text.split_whitespace().map(|w| self.analyzer().stem_owned(w)).collect::<Vec<_>>()
            })
        };
        let mut sums: FxHashMap<u64, f32> = FxHashMap::default();
        for slot in &slots {
            let mut best: FxHashMap<u64, f32> = FxHashMap::default();
            for stem in slot {
                let Some(word) = all_words().find(|w| self.analyzer().stem_owned(w) == *stem)
                else {
                    continue;
                };
                // A word with synonyms gives the sum of all, so it is asked for as a phrase, which counts
                // more in the title.
                let has_synonyms = self.synonyms && ["lamp", "lantern"].contains(&word);
                let one = if has_synonyms {
                    phrase_of(vec![word.to_owned()])
                } else {
                    terms(&[word], false, FieldMask::All)
                };
                for (id, score) in self.ask(one, req) {
                    let fields = stems_of(&self.docs[&id]);
                    if (0..3).any(|f| counts(f) && fields[f].contains(stem)) {
                        let in_title = has_synonyms
                            && fields[0].contains(stem)
                            && weights.is_none_or(|w| w[0] > 0.0);
                        let score = if in_title { score / 2.5 } else { score };
                        let best = best.entry(id).or_default();
                        *best = best.max(score);
                    }
                }
            }
            for (id, score) in best {
                *sums.entry(id).or_default() += score;
            }
        }
        for (id, sum) in &mut sums {
            if counts(0) && has_phrase(&stems_of(&self.docs[id])[0], &slots, *slop) {
                *sum *= 2.5;
            }
        }
        sums
    }

    /// What each document has for a search of today.
    fn ask(&self, query: QueryKind, req: &SearchRequest) -> FxHashMap<u64, f32> {
        let alone = SearchRequest {
            query,
            filter: req.filter.clone(),
            field_weights: req.field_weights,
            need_exact_total: true,
            enable_proximity_boost: req.enable_proximity_boost,
            limit: 1 << 20,
            ..SearchRequest::default()
        };
        let hits = self.engine.search_unclamped(&alone).unwrap().hits;
        hits.into_iter().map(|h| (h.id, h.score)).collect()
    }

    /// The sum of what the parts of `query` give to each document. Those that do not match can have one.
    fn scores(&self, query: &QueryKind, req: &SearchRequest) -> FxHashMap<u64, u128> {
        let mut sums: FxHashMap<u64, u128> = FxHashMap::default();
        let mut add = |scores: FxHashMap<u64, f32>| {
            for (id, score) in scores {
                *sums.entry(id).or_default() += whole_score(score);
            }
        };
        match query {
            QueryKind::MatchAll => {}
            QueryKind::Phrase { terms, open_end: true, .. } if terms.len() == 1 => {
                return self.scores(&simpler_phrase(query.clone()), req);
            }
            QueryKind::Phrase { open_start, open_end, .. } if *open_start || *open_end => {
                add(self.cut_phrase_scores(query, req));
            }
            QueryKind::Terms { .. } | QueryKind::Phrase { .. } => add(self.ask(query.clone(), req)),
            QueryKind::Combined { all, any, prefer, .. } => {
                for part in all.iter().chain(any).chain(prefer) {
                    for (id, sum) in self.scores(part, req) {
                        let doc = &self.docs[&id];
                        if self.matches(part, doc, req.field_weights, true) {
                            *sums.entry(id).or_default() += sum;
                        }
                    }
                }
            }
            part => {
                let (mut groups, _) = self.groups(part, true);
                if let QueryKind::InfixTerms { needles, .. } = part {
                    let mut seen = FxHashSet::default();
                    let mut new = needles.iter().map(|n| seen.insert(lowercase(n)));
                    groups.retain(|_| new.next() == Some(true));
                }
                for stems in groups {
                    let mut best: FxHashMap<u64, f32> = FxHashMap::default();
                    for stem in stems {
                        let known = |w: &&str| self.analyzer().stem_owned(w) == stem;
                        let Some(word) = all_words().find(known) else { continue };
                        let one = QueryKind::Terms {
                            terms: vec![word.to_owned()],
                            require_all: false,
                            field_mask: part.field_mask(),
                            highlight: false,
                        };
                        for (id, score) in self.ask(one, req) {
                            let best = best.entry(id).or_default();
                            *best = best.max(score);
                        }
                    }
                    add(best);
                }
            }
        }
        sums
    }

    fn check(&self, req: &SearchRequest) -> usize {
        let query = &req.query;
        let allowed = |d: &&DocInput| {
            req.filter.matches_doc(d)
                && !req.exclude_terms.iter().any(|t| {
                    let one = QueryKind::Terms {
                        terms: vec![t.clone()],
                        require_all: false,
                        field_mask: FieldMask::All,
                        highlight: false,
                    };
                    self.matches(&one, d, None, false)
                })
                && self.matches(query, d, req.field_weights, true)
        };
        let matched: Vec<&DocInput> = self.docs.values().filter(allowed).collect();
        // From the query as it was asked: making it simpler must change nothing.
        let (sums, scored) = (self.scores(query, req), super::plan::has_score(query));
        let score = |d: &DocInput| {
            if scored {
                sums.get(&d.id).map_or(0.0, |s| from_whole_score(*s))
            } else {
                1.0
            }
        };
        let key = |d: &DocInput| canonical_key(&self.engine.schema().fields, d);
        let mut want: Vec<(&DocInput, f32)> = matched.iter().map(|d| (*d, score(d))).collect();
        want.sort_by(|(a, x), (b, y)| {
            let by_id = a.id.cmp(&b.id);
            match req.sort_by {
                SortBy::Relevance if !scored => by_id,
                SortBy::Relevance => y.total_cmp(x).then_with(|| key(a).cmp(&key(b))),
                SortBy::YearDesc => b.year.cmp(&a.year).then(by_id),
                SortBy::YearAsc => a.year.cmp(&b.year).then(by_id),
                SortBy::IdAsc => by_id,
                SortBy::IdDesc => by_id.reverse(),
            }
        });
        let page: Vec<_> = want.iter().skip(req.offset).take(req.limit).collect();
        for (exact, facets) in [(true, false), (false, false), (false, true)] {
            let asked =
                SearchRequest { need_exact_total: exact, need_facets: facets, ..req.clone() };
            let found = self.engine.search(&asked).unwrap();
            let hits: Vec<_> = found.hits.iter().map(|h| (h.id, h.score)).collect();
            let text = || format!("{asked:?}");
            assert_eq!(
                hits.iter().map(|h| h.0).collect::<Vec<_>>(),
                page.iter().map(|h| h.0.id).collect::<Vec<_>>(),
                "{}\nfound {hits:?}\nwant {:?}",
                text(),
                page.iter().map(|h| (h.0.id, h.1)).collect::<Vec<_>>()
            );
            if req.sort_by == SortBy::Relevance {
                for (hit, want) in hits.iter().zip(&page) {
                    // A part that requires words with synonyms has a sum of its own, rounded once more.
                    let off = hit.1.to_bits().abs_diff(want.1.to_bits());
                    // A cut phrase is asked for word by word here, from scores that were multiplied.
                    let most = if self.synonyms && text().contains("open_") {
                        4
                    } else {
                        u32::from(self.synonyms)
                    };
                    assert!(off <= most, "{hit:?} {want:?} {}", text());
                }
            }
            if exact {
                let explained = SearchRequest { explain: true, ..asked.clone() };
                self.check_explained(&explained, &found);
            }
            if exact || facets {
                assert_eq!(found.total_hits, want.len() as u64, "{}", text());
            }
            if let Some(facets) = found.facets {
                let mut years: BTreeMap<u32, u64> = BTreeMap::new();
                let mut statuses: BTreeMap<String, u64> = BTreeMap::new();
                for (d, _) in &want {
                    *years.entry(d.year).or_default() += 1;
                    *statuses.entry(d.status.clone()).or_default() += 1;
                }
                years.remove(&0);
                statuses.remove("");
                assert_eq!(facets.years, years.into_iter().collect::<Vec<_>>(), "{}", text());
                assert_eq!(facets.statuses, statuses.into_iter().collect::<Vec<_>>(), "{}", text());
            }
        }
        want.len()
    }
}

impl World {
    /// An explanation changes no result, adds up, and names only what the document has where a part
    /// that matches looked for it.
    fn check_explained(&self, req: &SearchRequest, plain: &SearchResponse) {
        let found = self.engine.search(req).unwrap();
        let text = || format!("{req:?}");
        // In another order than by score, some searches give every hit the score 1.
        let by_score = req.sort_by == SortBy::Relevance;
        let score = |score: f32| if by_score { score } else { 1.0 };
        let hits =
            |r: &SearchResponse| r.hits.iter().map(|h| (h.id, score(h.score))).collect::<Vec<_>>();
        assert_eq!(hits(&found), hits(plain), "{}", text());
        for hit in &found.hits {
            let explained = hit.explanation.as_ref().unwrap();
            let is_near = |a: f32, b: f32| (a - b).abs() <= 1e-4 * a.abs().max(b.abs());
            if super::plan::has_score(&req.query) {
                let sum: f32 = explained.parts.iter().map(|p| p.score).sum();
                let total = explained.total_score;
                assert!(is_near(sum, total), "{sum} {total} {}", text());
            }
            if req.sort_by == SortBy::Relevance {
                assert_eq!(explained.total_score.to_bits(), hit.score.to_bits(), "{}", text());
            }
            if req.sort_by == SortBy::Relevance && super::plan::has_score(&req.query) {
                let (base, total) = (explained.base_score, explained.total_score);
                assert!(base <= total * 1.000_1, "{explained:?} {}", text());
            }
            if explained.parts.iter().all(|p| p.score == 0.0) {
                assert!(explained.terms.is_empty(), "{explained:?} {}", text());
                assert!(explained.matched_fields.is_empty(), "{explained:?} {}", text());
            }
        }
    }
}

/// `trees` random searches of an index.
fn compare(world: &World, seed: u64, trees: usize) {
    let trees = trees * std::env::var("MORE").map_or(1, |m| m.parse().unwrap());
    let seed = seed + std::env::var("SEED").map_or(0, |m| m.parse::<u64>().unwrap());
    let random = &mut Random(seed * 31 + 7);
    let mut with_hits = 0;
    for _ in 0..trees {
        let req = random.request();
        if req.check_size().is_ok() {
            with_hits += usize::from(world.check(&req) > 1);
        }
    }
    assert!(with_hits > trees / 4, "{with_hits} of {trees}");
}

#[test]
fn a_segment_is_as_the_plain_evaluation() {
    compare(&World::new(1, StemmerMode::None, 1, 150, 0), 1, 400);
    compare(&World::new(2, StemmerMode::English, 1, 150, 0), 2, 400);
}

#[test]
fn many_segments_and_memory_are_as_the_plain_evaluation() {
    compare(&World::new(3, StemmerMode::None, 5, 40, 60), 3, 400);
    compare(&World::new(4, StemmerMode::English, 2, 60, 90), 4, 400);
    compare(&World::new(6, StemmerMode::None, 3, 40, 2), 6, 400);
}

#[test]
fn many_windows_are_as_the_plain_evaluation() {
    compare(&World::new(5, StemmerMode::English, 1, 18_000, 5_000), 5, 25);
}

fn terms(words: &[&str], require_all: bool, field_mask: FieldMask) -> QueryKind {
    let terms = words.iter().map(|w| (*w).to_owned()).collect();
    QueryKind::Terms { terms, require_all, field_mask, highlight: false }
}

fn phrase(words: &[&str], slop: u32) -> QueryKind {
    let terms = words.iter().map(|w| (*w).to_owned()).collect();
    QueryKind::Phrase {
        terms,
        slop,
        cjk_cont: Vec::new(),
        open_start: false,
        open_end: false,
        field_mask: FieldMask::All,
        highlight: false,
    }
}

fn combined([all, any, none, prefer]: [Vec<QueryKind>; 4]) -> SearchRequest {
    let query = QueryKind::Combined { all, any, none, prefer, highlight: true };
    SearchRequest { query, ..SearchRequest::default() }
}

fn engine_with(name: &str, docs: &[DocInput], flush: bool) -> (std::path::PathBuf, TalonEngine) {
    let dir = std::env::temp_dir().join(format!("talon_{name}_{flush}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
    engine.upsert_batch_live(docs.to_vec()).unwrap();
    if flush {
        engine.flush_l0(1).unwrap();
    }
    (dir, engine)
}

#[test]
fn a_snippet_and_the_title_mark_every_part_that_is_found() {
    let far = "word ".repeat(60);
    let doc = |id, title: &str, body: &str| DocInput {
        id,
        title: title.to_owned(),
        body: body.to_owned(),
        ..DocInput::default()
    };
    let docs = [
        doc(
            1,
            "Leave",
            &format!("A paid note. {far}The Paid Leave of nurses in overtime, paid by drafts."),
        ),
        doc(2, "Paid leave for nurses", "Nothing here."),
        doc(3, "", "paid and very long leave, mugs, a handbok"),
        doc(4, "東京の休暇規定", "これは休暇規定の説明です"),
    ];
    let start = QueryKind::Prefix {
        prefix: "over".into(),
        field_mask: FieldMask::All,
        highlight: false,
        prefer_exact: false,
    };
    let title = |word| terms(&[word], false, FieldMask::Title);
    let typo = QueryKind::Fuzzy {
        term: "handbook".into(),
        max_dist: 1,
        field_mask: FieldMask::All,
        highlight: false,
    };
    for flush in [false, true] {
        let part = QueryKind::Infix {
            needle: "暇規".into(),
            field_mask: FieldMask::All,
            highlight: false,
        };
        let start_of_title = QueryKind::Prefix {
            prefix: "東京".into(),
            field_mask: FieldMask::Title,
            highlight: false,
            prefer_exact: false,
        };
        let (dir, engine) = engine_with("combined_marks", &docs, flush);
        for (req, id, title, snippet) in [
            (
                // The words of the phrase are not marked elsewhere, and the piece has most parts.
                combined([
                    vec![phrase(&["paid", "leave"], 0)],
                    vec![],
                    vec![],
                    vec![terms(&["nurse"], false, FieldMask::All), start.clone()],
                ]),
                1,
                Some("Leave"),
                "The <mark>Paid Leave</mark> of <mark>nurses</mark> in <mark>overtime</mark>, paid by drafts.",
            ),
            (
                combined([
                    vec![phrase(&["paid", "leave"], 0)],
                    vec![],
                    vec![],
                    vec![terms(&["nurse"], false, FieldMask::All)],
                ]),
                2,
                Some("<mark>Paid leave</mark> for <mark>nurses</mark>"),
                "Nothing here.",
            ),
            (
                combined([
                    vec![phrase(&["paid", "leave"], 4), typo.clone()],
                    vec![title("mug"), terms(&["mug", "zebra"], false, FieldMask::Body)],
                    vec![start.clone()],
                    vec![],
                ]),
                3,
                None,
                "<mark>paid and very long leave</mark>, <mark>mugs</mark>, a <mark>handbok</mark>",
            ),
            (
                // A part marks in its own fields only.
                combined([vec![title("leave"), terms(&["draft"], false, FieldMask::All)], vec![], vec![], vec![]]),
                1,
                Some("<mark>Leave</mark>"),
                "by <mark>drafts</mark>.",
            ),
            (
                // Without spaces, only the letters of a part are marked.
                combined([vec![part, start_of_title], vec![], vec![], vec![]]),
                4,
                Some("<mark>東京</mark>の休<mark>暇規</mark>定"),
                "これは休<mark>暇規</mark>定の説明です",
            ),
        ] {
            for explain in [false, true] {
                let found = engine.search(&SearchRequest { explain, ..req.clone() }).unwrap();
                let hit = found.hits.iter().find(|h| h.id == id).unwrap();
                assert_eq!(hit.highlighted_title.as_deref(), title);
                let text = hit.snippet.as_deref().unwrap();
                assert!(text.ends_with(snippet), "{text}");
                let marks = text.matches("<mark>").count();
                assert_eq!(marks, snippet.matches("<mark>").count(), "{text}");
            }
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn an_explanation_says_what_each_part_added() {
    for (seed, segments, in_memory) in [(11, 1, 0), (12, 3, 80)] {
        let world = World::new(seed, StemmerMode::English, segments, 60, in_memory);
        let random = &mut Random(seed);
        let mut seen = 0;
        for _ in 0..300 {
            let query = random.tree(0);
            let weights = FieldWeights { title: 5.0, code: 1.0, body: 0.5, heading: 2.0 };
            let req = SearchRequest {
                query,
                explain: true,
                field_weights: (random.below(4) == 0).then_some(weights),
                limit: 50,
                enable_proximity_boost: false,
                ..SearchRequest::default()
            };
            if req.check_size().is_err() {
                continue;
            }
            for hit in world.engine.search(&req).unwrap().hits {
                let explained = hit.explanation.unwrap();
                assert_eq!(explained.total_score.to_bits(), hit.score.to_bits());
                if super::plan::has_score(&req.query) {
                    let sum = explained.parts.iter().map(|p| whole_score(p.score)).sum();
                    let off = from_whole_score(sum).to_bits().abs_diff(hit.score.to_bits());
                    assert!(off <= 1, "{explained:?} {req:?}");
                }
                assert!(explained.parts.iter().all(|p| p.matched || p.score == 0.0));
                seen += 1;
            }
        }
        assert!(seen > 1_000, "{seen}");
    }
    let docs = [DocInput {
        id: 1,
        title: "Paid leave".into(),
        body: "for nurses".into(),
        ..DocInput::default()
    }];
    let (dir, engine) = engine_with("combined_parts", &docs, true);
    let part = |n| QueryKind::Prefix {
        prefix: n,
        field_mask: FieldMask::Title,
        highlight: false,
        prefer_exact: false,
    };
    let group = combined([
        vec![terms(&["nurse"], false, FieldMask::All), phrase(&["zz"], 0)],
        vec![],
        vec![],
        vec![],
    ])
    .query;
    let QueryKind::Combined { all, any, none, prefer, .. } = group else { unreachable!() };
    let group = QueryKind::Combined { all, any, none, prefer, highlight: false };
    let req = combined([
        vec![phrase(&["paid", "leave"], 0)],
        vec![],
        vec![],
        vec![part("no".into()), group],
    ]);
    let found = engine.search(&SearchRequest { explain: true, ..req }).unwrap();
    let parts = &found.hits[0].explanation.as_ref().unwrap().parts;
    let shown: Vec<_> = parts.iter().map(|p| (p.part.as_str(), p.matched, p.score > 0.0)).collect();
    assert_eq!(
        shown,
        [
            ("\"paid leave\"", true, true),
            ("@title no*", false, false),
            ("nurse", true, false),
            ("\"zz\"", false, false),
        ]
    );
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn plain_words_anywhere_in_the_tree_find_near_ones() {
    let doc = |id, title: &str, body: &str| DocInput {
        id,
        title: title.to_owned(),
        body: body.to_owned(),
        ..DocInput::default()
    };
    let docs = [
        doc(1, "attendance policy", "paid leave"),
        doc(2, "attendance rules", "paid leave and handbook"),
        doc(3, "other", "attendant"),
    ];
    let (dir, engine) = engine_with("combined_typos", &docs, true);
    let inner = QueryKind::Combined {
        all: vec![],
        any: vec![terms(&["atendance"], false, FieldMask::Title), phrase(&["zz", "zz"], 0)],
        none: vec![],
        prefer: vec![],
        highlight: false,
    };
    let req = combined([
        vec![phrase(&["paid", "leave"], 0), inner],
        vec![],
        vec![terms(&["handbok"], false, FieldMask::Title), phrase(&["handbok"], 0)],
        vec![],
    ]);
    let found = engine.search(&SearchRequest { allow_typos: true, ..req.clone() }).unwrap();
    let similar = vec!["attendance".to_owned()];
    assert_eq!(found.similar_words, [SimilarWords { word: "atendance".into(), similar }]);
    assert_eq!(found.hits.iter().map(|h| h.id).collect::<Vec<_>>(), [1, 2]);
    assert!(engine.search(&req).unwrap().hits.is_empty());
    let suggested = engine.search(&SearchRequest { suggest_spelling: true, ..req }).unwrap();
    assert_eq!((suggested.hits.len(), suggested.did_you_mean), (0, None));
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn typed_groups_find_near_words_and_are_suggested_and_completed() {
    let docs = [
        DocInput {
            id: 1,
            title: "attendance policy".into(),
            body: "paid leave".into(),
            ..DocInput::default()
        },
        DocInput { id: 2, title: "attendance rules".into(), ..DocInput::default() },
    ];
    let (dir, engine) = engine_with("combined_typed", &docs, true);
    let ask = |query: &str, allow_typos, suggest_spelling| {
        let query = query.to_owned();
        let typed = ParsedSearchRequest {
            query,
            allow_typos,
            suggest_spelling,
            ..ParsedSearchRequest::default()
        };
        engine.search(&typed.into_search_request(engine.mapper()).unwrap()).unwrap()
    };
    let ids = |found: &SearchResponse| found.hits.iter().map(|h| h.id).collect::<Vec<_>>();
    let text = "\"paid leave\" AND (atendance~1 OR @title Atendance) -(atendance x*)";
    let found = ask(text, true, false);
    assert_eq!(ids(&found), [1]);
    assert_eq!(found.similar_words[0].similar, ["attendance"]);
    let suggested = ask(text, false, true).did_you_mean.unwrap();
    assert_eq!(suggested, text.replace("Atendance", "attendance"));
    // Nothing else is touched, and only letters that were searched are looked at.
    assert_eq!(ask("é \"atendance\" AND attendance", false, true).did_you_mean, None);
    let complete = |q: &str| engine.complete(&CompleteRequest::new(q)).unwrap().completions;
    assert_eq!(complete("\"paid leave\" AND (pol"), ["\"paid leave\" AND (policy"]);
    assert_eq!(complete("(@title mug) pol"), ["(@title mug) policy"]);
    for none in ["@title pol", "mug @title pol", "mug AND (red OR @code pol", "@body mug -pol"] {
        assert_eq!(complete(none), [""; 0], "{none}");
    }
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Whatever people type, a search with any option ends in an answer.
#[test]
fn any_typed_text_can_be_searched() {
    let world = World::new(21, StemmerMode::English, 2, 40, 50);
    let random = &mut Random(5);
    let signs = [
        "(",
        ")",
        "\"",
        "-",
        "~",
        "*",
        "|",
        " AND ",
        " OR ",
        " NOT ",
        " ",
        " ",
        "@title ",
        "@(",
        "~2",
        "é",
        "\0",
        "日",
        "\u{94d}दी",
        "हिन्",
        "\u{3099}",
        ":",
        "@nope ",
        "\"red mug\"",
        "mu*",
        "*ea*",
    ];
    for _ in 0..3_000 {
        let mut query = String::new();
        for _ in 0..random.below(16) {
            query.push_str(random.one(&signs));
            if random.below(2) == 0 {
                query.push_str(&random.word());
            }
        }
        let typed = ParsedSearchRequest {
            query: query.clone(),
            highlight: random.below(2) == 0,
            explain: random.below(3) == 0,
            need_facets: random.below(5) == 0,
            allow_typos: random.below(4) == 0,
            suggest_spelling: random.below(4) == 0,
            sort_by: random.one(&[SortBy::Relevance, SortBy::Relevance, SortBy::YearDesc]),
            ..ParsedSearchRequest::default()
        };
        let req = typed.into_search_request(world.engine.mapper());
        let found = world.engine.search(&req.unwrap_or_else(|e| panic!("{query:?}: {e}"))).unwrap();
        assert!(found.total_hits >= found.hits.len() as u64, "{query:?}");
        world.engine.complete(&CompleteRequest::new(&query)).unwrap();
    }
}

/// `text` as `LIKE` sees it when signs are spaces and capitals are small. Overlapping CJK bigrams
/// inside one contiguous run are joined with `\x1f` rather than space so space-separated phrases do
/// not conflate contiguous CJK runs with separated words.
fn plain(text: &str) -> String {
    let mut out = String::new();
    for (i, (word, cont)) in crate::analyzer::words_with_cont(text).enumerate() {
        if i > 0 {
            out.push(if cont { '\x1f' } else { ' ' });
        }
        out.push_str(&lowercase(word));
    }
    out
}

const LATIN: [&str; 8] = ["a", "b", "ab", "é", "ß", "7", "A", "É"];
// Signs that go on with a letter, or make another one of it, in the scripts of India and Japan.
const MARKED: [&str; 8] = ["क", "ि", "\u{94d}", "\u{93c}", "க", "\u{bcd}", "か", "\u{3099}"];

#[test]
fn a_cut_phrase_finds_what_like_finds_latin_none() {
    check_cut_phrase(StemmerMode::None, 31, LATIN);
}

#[test]
fn a_cut_phrase_finds_what_like_finds_latin_english() {
    check_cut_phrase(StemmerMode::English, 32, LATIN);
}

#[test]
fn a_cut_phrase_finds_what_like_finds_latin_german() {
    check_cut_phrase(StemmerMode::German, 33, LATIN);
}

#[test]
fn a_cut_phrase_finds_what_like_finds_marked_none() {
    check_cut_phrase(StemmerMode::None, 34, MARKED);
}

#[test]
fn a_cut_phrase_finds_what_like_finds_marked_english() {
    check_cut_phrase(StemmerMode::English, 35, MARKED);
}

/// A cut phrase finds what `LIKE` finds in the same text without signs and capitals. With a stemmer it
/// finds the other forms of the words too, and never less.
fn check_cut_phrase(stemmer: StemmerMode, seed: u64, letters: [&str; 8]) {
    let forms = [
        "leave", "leaves", "leaving", "left", "policy", "policies", "men", "man", "studied",
        "study", "runs", "running", "class", "classes", "is", "a", "as",
    ];
    let random = &mut Random(seed);
    let gaps = [" ", " ", " ", "  ", "-", ", ", ". ", "/", "\n", " & ", "_"];
    let mut text = |most: usize| {
        let mut text = String::new();
        for i in 0..=random.below(most) {
            if i > 0 {
                text.push_str(random.one(&gaps));
            }
            if random.below(3) == 0 {
                text.push_str(random.one(&forms));
            } else {
                (0..=random.below(3)).for_each(|_| text.push_str(random.one(&letters)));
            }
        }
        text
    };
    let docs: Vec<DocInput> = (1..=4_000)
        .map(|id| DocInput { id, title: text(3), body: text(12), ..DocInput::default() })
        .collect();
    let dir = crate::test_dir::TempDir::of("like", &seed.to_string(), false);
    let schema = IndexSchema { language: stemmer, ..IndexSchema::default() };
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    for part in docs.chunks(1_200) {
        engine.upsert_batch_live(part.to_vec()).unwrap();
        if part.len() == 1_200 {
            engine.flush_l0(1).unwrap();
        }
    }
    let texts: Vec<[String; 2]> =
        docs.iter().map(|d| [&d.title, &d.body].map(|t| format!(" {} ", plain(t)))).collect();
    let analyzer = Analyzer::new(stemmer);
    let known: FxHashSet<&str> =
        texts.iter().flatten().flat_map(|t| t.split([' ', '\x1f'])).collect();
    let (mut more, mut found_any) = (0, 0);
    for n in 0..2_000 {
        // A piece of a text, cut anywhere.
        let from = &texts[random.below(texts.len())][random.below(2)];
        let chars: Vec<char> = from.chars().collect();
        let start = random.below(chars.len());
        let piece: String = chars[start..].iter().take(2 + random.below(14)).collect();
        let piece = piece.trim();
        let (open_start, open_end) =
            [(true, true), (true, true), (true, false), (false, true)][n % 4];
        // No whole word starts with a mark, so there it is a sign between words.
        let is_no_word = !open_start && !piece.starts_with(char::is_alphanumeric);
        if piece.is_empty()
            || piece.contains('\x1f')
            || (piece.len() < 2 && open_start && open_end)
            || is_no_word
        {
            continue;
        }
        let typed = format!(
            "\"{}{piece}{}\"",
            ["", "*"][usize::from(open_start)],
            ["", "*"][usize::from(open_end)]
        );
        let title = n % 5 == 0;
        // A part or the start of one word is also typed without quotes.
        let is_alone = open_end && !piece.contains(' ') && n % 3 == 0;
        let typed = if is_alone { typed.replace('"', "") } else { typed };
        let query = if title { format!("@title {typed}") } else { typed };
        let mut req = parse_query(&query, 1_000);
        req.limit = 5_000;
        let mut found: Vec<u64> =
            engine.search_unclamped(&req).unwrap().hits.iter().map(|h| h.id).collect();
        found.sort_unstable();
        let is_sep = |b: u8| b == b' ' || b == 0x1f;
        let fields = if title { 0..1 } else { 0..2 };
        let has = |t: &[String; 2]| {
            t[fields.clone()].iter().any(|t| {
                t.char_indices().any(|(at, _)| {
                    t[at..].starts_with(piece)
                        && (open_start || at == 0 || is_sep(t.as_bytes()[at - 1]))
                        && (open_end
                            || at + piece.len() == t.len()
                            || is_sep(t.as_bytes()[at + piece.len()]))
                })
            })
        };
        let wanted: Vec<u64> =
            (1..).zip(&texts).filter(|(_, t)| has(t)).map(|(id, _)| id).collect();
        if stemmer == StemmerMode::None {
            assert_eq!(found, wanted, "{query}");
        } else {
            // The same with every form of the words that fit.
            let words: Vec<&str> = piece.split(' ').collect();
            let fits = |i: usize, w: &str| match (
                open_start && i == 0,
                open_end && i + 1 == words.len(),
            ) {
                (true, true) => w.contains(words[i]),
                (true, false) => w.ends_with(words[i]),
                (false, true) => w.starts_with(words[i]),
                // As in every phrase, by the stem of what is typed.
                (false, false) => analyzer.stem_owned(w) == analyzer.stem_owned(words[i]),
            };
            let slots: Vec<FxHashSet<String>> = (0..words.len())
                .map(|i| {
                    known
                        .iter()
                        .filter(|w| !w.is_empty() && fits(i, w))
                        .map(|w| analyzer.stem_owned(w))
                        .collect()
                })
                .collect();
            let forms = |t: &String| {
                // Split preserving whether each token was a CJK continuation (`\x1f`) or separated (` `).
                let mut tokens: Vec<(String, bool)> = Vec::new();
                let mut cont = false;
                let mut start = 0;
                for (i, b) in t.bytes().enumerate() {
                    if b == b' ' || b == 0x1f {
                        if i > start {
                            tokens.push((analyzer.stem_owned(&t[start..i]), cont));
                        }
                        cont = b == 0x1f;
                        start = i + 1;
                    }
                }
                if start < t.len() {
                    tokens.push((analyzer.stem_owned(&t[start..]), cont));
                }
                (0..tokens.len()).any(|at| {
                    at + slots.len() <= tokens.len()
                        && slots.iter().enumerate().all(|(k, slot)| {
                            slot.contains(&tokens[at + k].0) && (k == 0 || !tokens[at + k].1)
                        })
                })
            };
            let with_forms: Vec<u64> = (1..)
                .zip(&texts)
                .filter(|(_, t)| t[fields.clone()].iter().any(forms))
                .map(|(id, _)| id)
                .collect();
            assert_eq!(found, with_forms, "{query}");
            assert!(wanted.iter().all(|id| found.binary_search(id).is_ok()), "{query}");
            more += found.len() - wanted.len();
        }
        found_any += usize::from(!found.is_empty());
    }
    assert!(found_any > 1_000, "{found_any}");
    assert_eq!(more > 0, stemmer != StemmerMode::None);
}

#[test]
fn a_cut_phrase_with_one_word_per_slot_counts_every_match() {
    let mut rng = Random(87159);
    let docs: Vec<_> = (1..=700)
        .map(|id| DocInput {
            id,
            title: rng.one(&["family leave", "leave family", "family paid leave"]).to_owned(),
            body: rng.one(&["family leave", "", "leave leave"]).to_owned(),
            ..DocInput::default()
        })
        .collect();
    for flush in [false, true] {
        let (dir, engine) = engine_with("cut_single", &docs, flush);
        for (cut, exact) in [
            ("\"*mily leav*\"", "\"family leave\""),
            ("\"*mily leav*\"~1", "\"family leave\"~1"),
            ("\"*ave leav*\"", "\"leave leave\""),
        ] {
            let mut req = parse_query(exact, 3);
            req.need_exact_total = true;
            let want = engine.search(&req).unwrap();
            let found = engine.search(&parse_query(cut, 3)).unwrap();
            assert!(want.total_hits > 3);
            assert_eq!(found.total_hits, want.total_hits, "{cut}");
            assert_eq!(found.hits.len(), want.hits.len());
            for (hit, other) in found.hits.iter().zip(&want.hits) {
                assert_eq!((hit.id, hit.score), (other.id, other.score), "{cut}");
            }
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_cut_phrase_finds_and_marks_other_forms() {
    let doc = |id, body: &str| DocInput { id, body: body.to_owned(), ..DocInput::default() };
    let docs = [doc(1, "Unpaid-Leaving nurses"), doc(2, "paid leave"), doc(3, "leave paid")];
    for flush in [false, true] {
        let (dir, engine) = engine_with("cut_forms", &docs, flush);
        for (text, ids) in [
            ("\"*id leave\"", &[1, 2][..]),
            ("\"*id leavin*\"", &[1, 2]),
            ("\"unpaid leave nur*\"", &[1]),
            ("\"*id nurs*\"~1", &[1]),
            ("\"*id nurs*\"", &[]),
            ("\"*zz leav*\"", &[]),
        ] {
            let mut req = parse_query(text, 9);
            req.query.set_highlight(true);
            req.explain = true;
            let found = engine.search(&req).unwrap();
            let mut hits: Vec<u64> = found.hits.iter().map(|h| h.id).collect();
            hits.sort_unstable();
            assert_eq!(hits, ids, "{text}");
            for hit in &found.hits {
                let snippet = hit.snippet.as_deref().unwrap();
                assert!(snippet.contains("aid") && snippet.contains("<mark>"), "{snippet}");
                let parts = &hit.explanation.as_ref().unwrap().parts;
                assert_eq!((parts[0].part.as_str(), parts[0].score), (text, hit.score));
            }
        }
        let mut none = parse_query("\"*zz leav*\"", 9);
        none.explain = true;
        let why = engine.search(&none).unwrap().no_hits.unwrap();
        assert_eq!(why.reason, "no document has `*zz` in title, body");
        assert_eq!(why.words[1].word, "leav*");
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// More words than are read one by one, two of them in a single document beside the first one that
/// the filter lets through.
#[test]
fn single_words_before_the_filter_are_passed() {
    let edge = u64::from(super::combined::STRETCH);
    let doc = |id: u64| {
        let word = |n: u64| format!("w{}{}", char::from(b'a' + n as u8), "q");
        DocInput {
            id,
            tenant_id: if id < edge { 1 } else { 2 },
            body: match id {
                _ if id + 1 == edge => "wbefore".into(),
                _ if id == edge => "wfirst".into(),
                _ if id > edge => word(id % 9),
                _ => word(id % 9) + " other",
            },
            ..DocInput::default()
        }
    };
    let (dir, engine) =
        engine_with("combined_single", &(0..edge + 20).map(doc).collect::<Vec<_>>(), true);
    let start = QueryKind::Prefix {
        prefix: "w".into(),
        field_mask: FieldMask::All,
        highlight: false,
        prefer_exact: false,
    };
    let req = SearchRequest {
        filter: FilterSpec { tenant_id: Some(2), ..FilterSpec::default() },
        sort_by: SortBy::IdAsc,
        need_exact_total: true,
        limit: 100,
        ..combined([vec![start], vec![], vec![phrase(&["zz"], 0)], vec![]])
    };
    let found = engine.search(&req).unwrap();
    let ids: Vec<u64> = found.hits.iter().map(|h| h.id).collect();
    assert_eq!(ids, (edge..edge + 20).collect::<Vec<_>>());
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_json_search_keeps_its_scores_parts_and_spelling_when_it_is_made_simpler() {
    let docs = [
        DocInput { id: 1, body: "leaving leader attendance".into(), ..DocInput::default() },
        DocInput { id: 2, body: "leader draft".into(), ..DocInput::default() },
    ];
    let (dir, engine) = engine_with("combined_simpler", &docs, true);
    let start = QueryKind::Prefix {
        prefix: "lea".into(),
        field_mask: FieldMask::All,
        highlight: false,
        prefer_exact: false,
    };
    let score = |req: &SearchRequest| {
        engine.search(req).unwrap().hits.iter().find(|h| h.id == 1).unwrap().score
    };
    let one = combined([vec![start.clone()], vec![], vec![], vec![]]);
    let most = ["leaving", "leader"].map(|w| score(&parse_query(w, 10)));
    assert_eq!(score(&one), most[0].max(most[1]));
    let found = engine.search(&SearchRequest { explain: true, ..one }).unwrap();
    assert_eq!(found.hits[0].explanation.as_ref().unwrap().parts.len(), 1);

    let wrong = combined([
        vec![terms(&["atendance"], false, FieldMask::All)],
        vec![],
        vec![terms(&["draft"], false, FieldMask::All)],
        vec![],
    ]);
    let found = engine.search(&SearchRequest { suggest_spelling: true, ..wrong }).unwrap();
    assert_eq!(found.did_you_mean, None);
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_list_that_must_match_finds_nothing_in_any_place() {
    let docs = [DocInput { id: 1, body: "mug".into(), ..DocInput::default() }];
    for flush in [false, true] {
        let (dir, engine) = engine_with("combined_empty", &docs, flush);
        let (none, mug) =
            (terms(&[], true, FieldMask::All), terms(&["mug"], false, FieldMask::All));
        for all in [vec![none.clone(), mug.clone()], vec![mug, none]] {
            assert_eq!(
                engine.search(&combined([all, vec![], vec![], vec![]])).unwrap().total_hits,
                0
            );
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn an_exclusion_in_a_group_is_named_as_the_reason() {
    let docs = [DocInput { id: 1, body: "doctor intern".into(), ..DocInput::default() }];
    let (dir, engine) = engine_with("combined_reason", &docs, true);
    for query in ["nurse OR (doctor -intern)", "doctor AND (doct* AND (doctor -\"intern\"))"] {
        let found =
            engine.search(&SearchRequest { explain: true, ..parse_query(query, 10) }).unwrap();
        let why = found.no_hits.unwrap();
        assert_eq!(why.without_excluded, Some(1), "{query}: {why:?}");
        assert!(why.reason.ends_with("has an excluded word"), "{why:?}");
    }
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_explanation_names_a_word_only_where_its_part_looked() {
    let docs = [DocInput {
        id: 1,
        title: "paid leave".into(),
        code: "nurse".into(),
        ..DocInput::default()
    }];
    for flush in [false, true] {
        let (dir, engine) = engine_with("combined_fields", &docs, flush);
        let req =
            SearchRequest { explain: true, ..parse_query("@title \"paid leave\" @body nurse", 10) };
        let found = engine.search(&req).unwrap();
        let explained = found.hits[0].explanation.as_ref().unwrap();
        assert_eq!(explained.matched_fields, ["title"]);
        let words: Vec<&str> = explained.terms.iter().map(|t| t.term.as_str()).collect();
        assert_eq!(words, ["paid", "leav"]);
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn an_excluded_document_corrects_no_word() {
    let doc = |id, title: &str, body: &str| DocInput {
        id,
        title: title.into(),
        body: body.into(),
        ..DocInput::default()
    };
    let docs =
        [doc(1, "attendance", "old draft"), doc(2, "other", "policy"), doc(3, "draft", "manager")];
    for flush in [false, true] {
        let (dir, engine) = engine_with("combined_excluded_typos", &docs, flush);
        for (query, want) in [
            ("atendance", Some("attendance")),
            ("atendance -\"old draft\"", None),
            ("atendance -\"old policy\"", Some("attendance -\"old policy\"")),
            ("zz OR (atendance -\"old draft\")", None),
            ("(zz -\"old draft\") OR atendance", Some("(zz -\"old draft\") OR attendance")),
            ("manadger -(@title draft)", None),
            ("manadger -(@body draft)", Some("manager -(@body draft)")),
            ("zz OR (manadger -(@title draft))", None),
        ] {
            let ask = ParsedSearchRequest {
                query: query.into(),
                suggest_spelling: true,
                ..ParsedSearchRequest::default()
            };
            let req = ask.into_search_request(engine.mapper()).unwrap();
            assert_eq!(engine.search(&req).unwrap().did_you_mean.as_deref(), want, "{query}");
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn text_with_too_many_parentheses_does_not_find_everything() {
    let docs = [DocInput { id: 1, body: "mug".into(), ..DocInput::default() }];
    let (dir, engine) = engine_with("combined_deep", &docs, true);
    for deep in [9, 33, 5_000] {
        let text = format!("{}absent* AND b{}", "(a* OR ".repeat(deep), ")".repeat(deep));
        assert_eq!(engine.search_parsed(&text, 10).is_err(), deep > 32, "{deep}");
        assert!(engine.search(&parse_query(&text, 10)).unwrap().hits.is_empty(), "{deep}");
        let text = format!("{}absent*{}", "(".repeat(deep), ")".repeat(deep));
        assert_eq!(engine.search_parsed(&text, 10).is_err(), deep > 32, "{deep}");
        assert!(engine.search(&parse_query(&text, 10)).unwrap().hits.is_empty(), "{deep}");
    }
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_text_that_is_too_large_finds_nothing_and_completes_nothing() {
    let docs = [DocInput { id: 1, body: "handbook".into(), ..DocInput::default() }];
    let (dir, engine) = engine_with("combined_large", &docs, true);
    for (spaces, fits) in [(256 * 1024 - 5, true), (256 * 1024 - 4, false)] {
        let text = format!("{}handb", " ".repeat(spaces));
        let words = engine.complete(&CompleteRequest::new(&text)).unwrap().completions;
        assert_eq!(!words.is_empty(), fits);
        assert_eq!(engine.search_parsed(&text, 10).is_ok(), fits);
        let whole = format!("{}handbook", &text[..text.len() - 8]);
        assert_eq!(engine.search(&parse_query(&whole, 10)).unwrap().hits.len(), usize::from(fits));
    }
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_explanation_adds_up_in_every_order() {
    let docs = [DocInput { id: 1, body: "paid leave overtime".into(), ..DocInput::default() }];
    for flush in [false, true] {
        let (dir, engine) = engine_with("combined_order", &docs, flush);
        for sort_by in [SortBy::Relevance, SortBy::IdAsc, SortBy::YearDesc] {
            let query = parse_query("\"paid leave\" AND over*", 10);
            let found = engine.search(&SearchRequest { explain: true, sort_by, ..query }).unwrap();
            let explained = found.hits[0].explanation.as_ref().unwrap();
            let sum = explained.parts.iter().map(|p| whole_score(p.score)).sum();
            assert_eq!(explained.total_score, from_whole_score(sum), "{sort_by:?}");
            assert!(explained.parts.iter().all(|p| p.score > 0.0));
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_pattern_marks_every_form_of_its_words_and_nothing_in_a_field_without_weight() {
    let docs = [DocInput {
        id: 1,
        title: "Leaving early".into(),
        body: "They leave, and leavings stay".into(),
        ..DocInput::default()
    }];
    for flush in [false, true] {
        let (dir, engine) = engine_with("combined_forms", &docs, flush);
        let weights = FieldWeights { title: 1.0, code: 1.0, body: 0.0, heading: 1.0 };
        for (query, field_weights, title, body) in [
            (
                "leavin* AND earl*",
                None,
                "<mark>Leaving</mark> <mark>early</mark>",
                "They <mark>leave</mark>, and <mark>leavings</mark> stay",
            ),
            (
                "@body *eavin* AND the*",
                None,
                "Leaving early",
                "<mark>They</mark> <mark>leave</mark>, and <mark>leavings</mark> stay",
            ),
            (
                "leavin* AND earl*",
                Some(weights),
                "<mark>Leaving</mark> <mark>early</mark>",
                "They leave, and leavings stay",
            ),
        ] {
            let mut req = SearchRequest { field_weights, ..parse_query(query, 10) };
            req.query.set_highlight(true);
            let hit = engine.search(&req).unwrap().hits.remove(0);
            assert_eq!(hit.highlighted_title.as_deref(), Some(title), "{query}");
            assert_eq!(hit.snippet.as_deref(), Some(body), "{query}");
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_word_in_memory_does_not_make_the_ends_of_a_phrase_the_same_on_disk() {
    let doc = |id, body: &str| DocInput { id, body: body.into(), ..DocInput::default() };
    let (dir, engine) = engine_with("combined_ends", &[doc(1, "cat bat"), doc(2, "bat cat")], true);
    let check = |when: &str| {
        for query in ["\"*at cat\"", "\"*at cat\" OR zzz*"] {
            let req = parse_query(query, 10);
            let ids: Vec<u64> = engine.search(&req).unwrap().hits.iter().map(|h| h.id).collect();
            assert_eq!(ids, [2], "{when}: {query}");
            let mut found = Vec::new();
            engine.search_ids(&req, None).unwrap().read_numbers(&mut found);
            assert_eq!(found, [2], "{when}: {query}");
        }
    };
    check("before");
    engine.upsert_live(doc(3, "cat")).unwrap();
    check("with the word in memory");
    engine.flush_l0(1).unwrap();
    check("with it in a segment of its own");
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn groups_that_are_too_deep_leave_out_no_part_of_the_search() {
    let docs = [DocInput { id: 1, body: "hit".into(), ..DocInput::default() }];
    let (dir, engine) = engine_with("combined_depth", &docs, true);
    // `(hit* OR b1 AND (b2* OR b3 AND (...)))`, where no group can be joined with the one around it.
    let nested = |deep: usize| {
        (0..deep).rev().fold("x".to_owned(), |inner, i| format!("(hit* OR b{i} AND {inner})"))
    };
    let mut refused = 0;
    for deep in 1..12 {
        for query in [format!("absent AND {}", nested(deep)), format!("hit -{}", nested(deep))] {
            let found = engine.search(&parse_query(&query, 10)).unwrap();
            assert!(found.hits.is_empty(), "{query}");
            let checked = engine.search_parsed(&query, 10);
            assert!(checked.is_err() || checked.unwrap().hits.is_empty(), "{query}");
            let typed = ParsedSearchRequest { query, ..ParsedSearchRequest::default() };
            refused += usize::from(typed.into_search_request(engine.mapper()).is_err());
        }
    }
    assert!((4..20).contains(&refused), "{refused}");
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_word_in_two_places_is_corrected_whichever_comes_first() {
    let doc = |id, title: &str, body: &str| DocInput {
        id,
        title: title.into(),
        body: body.into(),
        ..DocInput::default()
    };
    let docs = [doc(1, "other", "attendance"), doc(2, "old draft", "manager")];
    for flush in [false, true] {
        let (dir, engine) = engine_with("combined_two_places", &docs, flush);
        for (query, corrected, ids) in [
            ("@title atendance OR @body atendance", true, &[1][..]),
            ("@body atendance OR @title atendance", true, &[1]),
            ("(manadger -\"old draft\") OR (@body manadger)", true, &[2]),
            ("(@body manadger) OR (manadger -\"old draft\")", true, &[2]),
            ("(manadger -\"old draft\") OR (@body manadger -(@title draft))", false, &[]),
            ("(@body manadger -(@title draft)) OR (manadger -\"old draft\")", false, &[]),
            ("(zz -(attendance)) OR @body atendance", true, &[1]),
            ("@body atendance -(@title attendance)", true, &[1]),
            ("atendance -attendance", false, &[]),
        ] {
            let (allow_typos, suggest_spelling) = (true, true);
            let typed = Some(query.to_owned());
            let req = parse_query(query, 10);
            let req = SearchRequest { allow_typos, suggest_spelling, typed, ..req };
            let found = engine.search(&req).unwrap();
            assert_eq!(found.did_you_mean.is_some(), corrected, "{query}");
            assert_eq!(found.hits.iter().map(|h| h.id).collect::<Vec<_>>(), ids, "{query}");
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_limit_is_the_same_for_a_search_as_text_and_as_json() {
    let (dir, engine) = engine_with("combined_limits", &[], true);
    // Each as text and as JSON, and whether many of them fit.
    for (text, word, open_start, open_end, most, first) in [
        ("\"?*\"", "?", false, true, 32, 0x430),
        ("\"*??*\"", "??", true, true, 32, 0x430),
        ("\"*?\"", "?", true, false, 4, 0x430),
        ("\"*?mily\"", "?mily", true, false, 32, 0x430),
        // The cut end is one letter of Chinese after a word.
        ("\"mily?*\"", "mily?", false, true, 4, 0x6c34),
        ("\"*?mily\"", "?mily", true, false, 4, 0x6c34),
        // Of more letters, two make a word.
        ("\"*水?\"", "水?", true, false, 8, 0x6c34),
        ("\"*水火?\"", "水火?", true, false, 8, 0x6c34),
        ("\"水火?*\"", "水火?", false, true, 8, 0x6c34),
        ("\"mily水?*\"", "mily水?", false, true, 8, 0x6c34),
    ] {
        for count in [most, most + 1] {
            let letter = |i: usize| char::from_u32(first + i as u32).unwrap().to_string();
            let texts: Vec<String> = (0..count).map(|i| text.replace('?', &letter(i))).collect();
            // In two fields, or the parts of words are one list with a limit of its own.
            let texts: Vec<String> = (0..)
                .zip(texts)
                .map(|(i, t)| format!("@{} {t}", ["title", "body"][i % 2]))
                .collect();
            let typed = ParsedSearchRequest {
                query: texts.join(" AND "),
                ..ParsedSearchRequest::default()
            };
            let all = (0..count).map(|i| QueryKind::Phrase {
                terms: vec![word.replace('?', &letter(i))],
                slop: 0,
                cjk_cont: Vec::new(),
                open_start,
                open_end,
                field_mask: [FieldMask::Title, FieldMask::Body][i % 2],
                highlight: false,
            });
            let json = combined([all.collect(), vec![], vec![], vec![]]);
            let fits =
                [typed.into_search_request(engine.mapper()).is_ok(), json.check_size().is_ok()];
            assert_eq!(fits, [count == most; 2], "{count} of {text}");
        }
    }
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_prefix_marks_nothing() {
    let docs = [DocInput { id: 1, body: "red mug".into(), ..DocInput::default() }];
    for flush in [false, true] {
        let (dir, engine) = engine_with("combined_empty_prefix", &docs, flush);
        let empty = |fields| QueryKind::Prefix {
            prefix: String::new(),
            field_mask: fields,
            highlight: false,
            prefer_exact: false,
        };
        let mug = vec![terms(&["mug"], false, FieldMask::All)];
        let req =
            combined([mug, vec![], vec![], vec![empty(FieldMask::All), empty(FieldMask::Body)]]);
        let hit = engine.search(&req).unwrap().hits.remove(0);
        assert_eq!(hit.snippet.as_deref(), Some("red <mark>mug</mark>"));
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn an_explanation_has_only_the_words_that_made_the_score() {
    let docs = [DocInput { id: 1, body: "cat car dog leave".into(), ..DocInput::default() }];
    for flush in [false, true] {
        let (dir, engine) = engine_with("combined_base", &docs, flush);
        let start = |prefix: &str| QueryKind::Prefix {
            prefix: prefix.into(),
            field_mask: FieldMask::All,
            highlight: false,
            prefer_exact: false,
        };
        let two = parse_query("ca* AND dog AND *ea*", 10);
        for (req, words) in [(combined([vec![start("ca")], vec![], vec![], vec![]]), 1), (two, 3)] {
            let found = engine.search(&SearchRequest { explain: true, ..req }).unwrap();
            let explained = found.hits[0].explanation.as_ref().unwrap();
            assert_eq!(explained.terms.len(), words, "{explained:?}");
            assert!((explained.base_score - explained.total_score).abs() < 1e-5, "{explained:?}");
            assert!(explained.proximity_or_phrase_boost < 1e-5, "{explained:?}");
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The marks of a text that is read in many pieces are those of its lines, one by one.
#[test]
fn a_long_text_is_marked_as_its_lines_are() {
    let random = &mut Random(77);
    let line = |random: &mut Random| random.words(12).join(" ") + ".";
    let lines: Vec<String> = (0..400).map(|_| line(random)).collect();
    // A word that nothing looks for, so that no phrase goes from one line into the next.
    let gap = " x ".repeat(40);
    let title = lines.join(&gap);
    let mut docs = vec![DocInput { id: 1, title, ..DocInput::default() }];
    let short =
        |(line, id): (&String, u64)| DocInput { id, title: line.clone(), ..DocInput::default() };
    docs.extend(lines.iter().zip(2..).map(short));
    let (dir, engine) = engine_with("combined_long", &docs, true);
    for query in [
        "red* OR \"paid leave\" OR \"mug policy\"~3",
        "\"*ave mug*\" OR \"red mug policy\"~32 OR *ea*",
        "nurse OR \"red red\"~5 OR \"mug red\"",
    ] {
        let mut req = SearchRequest { limit: 1_000, ..parse_query(query, 10) };
        req.query.set_highlight(true);
        req.query = QueryKind::Combined {
            all: vec![],
            any: vec![QueryKind::MatchAll],
            none: vec![],
            prefer: vec![{
                req.query.set_highlight(false);
                req.query
            }],
            highlight: true,
        };
        let hits = engine.search(&req).unwrap().hits;
        let title = |id| {
            let hit = hits.iter().find(|h| h.id == id).unwrap();
            hit.highlighted_title.clone().unwrap()
        };
        let want: Vec<String> = (2..402).map(title).collect();
        let marks = want.join("").matches("<mark>").count();
        assert!(marks > 100, "{query}: {marks}");
        assert_eq!(title(1), want.join(&gap), "{query}");
    }
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn expanded_searches_give_the_same_answers_with_or_without_workers() {
    let mut random = Random(17);
    let docs: Vec<_> = (1..=400).map(|id| random.doc(id)).collect();
    let (dir, engine) = engine_with("threads", &docs[..100], true);
    for part in docs[100..].chunks(100) {
        engine.ingest_segment_from_docs(part, 1).unwrap();
    }
    for q in ["handbok~1", "*andb*", "pol*", "\"paid leave\""] {
        let parsed = ParsedSearchRequest {
            query: q.to_owned(),
            profile: true,
            limit: 5,
            need_exact_total: true,
            need_facets: true,
            ..ParsedSearchRequest::default()
        };
        let req = parsed.into_search_request(engine.mapper()).unwrap();
        let search = |parallel| {
            super::FORCE_THREADS.set(Some(parallel));
            let mut result = engine.search(&req).unwrap();
            super::FORCE_THREADS.set(None);
            assert_eq!(result.profile.take().unwrap().parallel, parallel, "{q}");
            serde_json::to_value(result).unwrap()
        };
        assert_eq!(search(false), search(true), "{q}");
    }
    drop(engine);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A search in memory looks for few IDs in the lists of the words, asks about the first documents of a long
/// list one by one, and looks up the whole list for more.
#[test]
fn a_list_of_ids_leaves_scores_and_order_as_they_are() {
    check_lists_of_ids("id_lists", Vec::new());
    check_lists_of_ids("id_lists_synonyms", vec![vec!["red".into(), "nurse".into()]]);
}

fn check_lists_of_ids(name: &str, synonyms: Vec<Vec<String>>) {
    const IDS: usize = 1_500;
    let mut random = Random(43);
    let mut docs: Vec<DocInput> = (1..=IDS as u64).map(|id| random.doc(id)).collect();
    docs[700].body = "xba".to_owned();
    let dir = std::env::temp_dir().join(format!("talon_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let schema = IndexSchema { synonyms: synonyms.into(), ..IndexSchema::default() };
    let engine = TalonEngine::create_empty(&dir, schema).unwrap();
    engine.upsert(docs).unwrap();
    // Replaced and deleted documents stay in the lists.
    for _ in 0..2 {
        engine.upsert((0..200).map(|at| random.doc(at * 7 + 1)).collect()).unwrap();
        let gone: Vec<u64> = (0..40).map(|_| random.below(IDS) as u64).collect();
        engine.delete_batch_live(&gone).unwrap();
    }
    let mut lists = Vec::new();
    for length in [0, 1, 3, 10, 31, 33, 400, 3_000] {
        let mut list: Vec<u64> = (0..length).map(|_| random.below(IDS * 2) as u64).collect();
        lists.push(list.clone());
        list.sort_unstable();
        lists.push(list);
    }
    let ids = |ids: &[u64]| FilterSpec {
        id_filter: Some(Box::new(IdFilter { ids: Some(ids.to_vec()), ..IdFilter::default() })),
        ..FilterSpec::default()
    };
    let (mut some, mut narrow) = (0, 0);
    for round in 0..250 {
        let part = random.part();
        let query = match round % 6 {
            0 => QueryKind::MatchAll,
            1 => terms(&["xba", "red"], false, FieldMask::All),
            2 => terms(&["red", "leave"], true, FieldMask::All),
            3 => combined([vec![part], vec![random.part(), random.part()], vec![], vec![]]).query,
            _ => part,
        };
        let sort_by = random.one(&[SortBy::Relevance, SortBy::IdDesc, SortBy::YearDesc]);
        let all = SearchRequest {
            query,
            sort_by,
            limit: 10_000,
            need_exact_total: true,
            ..SearchRequest::default()
        };
        let every = engine.search_unclamped(&all).unwrap().hits;
        let list = random.one(&lists);
        let only = ids(&list);
        let mut without = FilterSpec::default();
        without.id_filter_mut().exclude_ids = Some(list.clone());
        let mut both = without.clone();
        both.id_filter_mut().ids = Some((0..IDS as u64).step_by(90).collect());
        both.year_min = Some(2021);
        let mut any = FilterSpec::default();
        let live = FilterSpec { status: Some("live".to_owned()), ..FilterSpec::default() };
        any.push_any_group(vec![only.clone(), live]);
        for filter in [only, without, both, any] {
            let passes = |id| filter.matches_doc(&engine.get_doc(id).unwrap().unwrap());
            let kept = every.iter().filter(|hit| passes(hit.id));
            let want: Vec<_> = kept.map(|hit| (hit.id, hit.score.to_bits())).collect();
            for limit in [5, 10_000] {
                let req = SearchRequest { filter: filter.clone(), limit, ..all.clone() };
                let found = engine.search_unclamped(&req).unwrap();
                let hits: Vec<_> = found.hits.iter().map(|h| (h.id, h.score.to_bits())).collect();
                assert_eq!(hits, want[..want.len().min(limit)], "{req:?}");
                assert_eq!(found.total_hits, want.len() as u64, "{req:?}");
            }
            some += usize::from(!want.is_empty());
            narrow += usize::from(list.len() < 31 && !want.is_empty());
        }
    }
    assert!(some > 500 && narrow > 150, "{some} {narrow}");
    drop(engine);
    std::fs::remove_dir_all(dir).unwrap();
}

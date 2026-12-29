//! Lets the rare words of a search also find words near them, which count less. Also joins two words that
//! documents have as one, and takes one apart that they have as two.

use super::correct::{as_documents_write_it, can_be_typo, near_words, Correction, MAX_WORD_BYTES};
use super::{complete, no_hits, search_parts, Part};
use crate::analyzer::{lowercase, push_indexed, Analyzer};
use crate::clock::Ticks;
use crate::doc::{DocInput, FieldMask, FilterSpec, QueryKind, SearchRequest, SimilarWords};
use crate::keyed::KeyedMap;
use crate::schema::IndexSchema;
use roaring::RoaringBitmap;
use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::io;

/// A word gets near words when fewer documents have it, or fewer than one in `SHARE` of all.
const RARE: u64 = 30;
const SHARE: u64 = 3000;
/// The letters that a word needs for near words, and for those that are two edits away.
const ONE_EDIT: usize = 4;
const TWO_EDITS: usize = 7;
/// A near word is in at least this many times as many documents as the word itself.
const MORE: u64 = 3;
/// For so many words of a search near ones are looked for, and each takes so many.
const MOST_WORDS: usize = 10;
const MOST_NEAR: usize = 5;
/// What one edit leaves of the score, and each place further down the list.
const EDIT: f32 = 0.7;
const PLACE: f32 = 0.8;
/// Two swapped letters and a double one written single, or the reverse, are likelier than other edits.
const LIKELY: f32 = 0.8;
/// The most that the edits of a word alone may cost for each of its letters. No other word helps there.
const ALONE: f32 = 0.2;
/// A word alone of at most `SHORT` letters needs near words in this many documents, or in one of
/// `SHORT_SHARE` where that is less.
const SHORT: usize = 5;
const SHORT_DOCS: u64 = 10;
const SHORT_SHARE: u64 = 200;
/// Leaves so little that all documents with a word alone come before those with near ones.
const BELOW: f32 = 0.01;
/// A word is taken apart when this many documents have both halves side by side.
const BESIDE: u64 = 10;
/// So many bytes of the documents tell whether accents are usual in them, which they are from one letter in
/// `ACCENT_SHARE` bytes. In French or German it is one in 100 or fewer.
const ENOUGH_READ: usize = 4096;
const ACCENT_SHARE: usize = 1024;

/// For each word of a search, in lowercase, the stems near it with what is left of their score.
pub(super) type Near = KeyedMap<String, Vec<(String, f32)>>;

/// What a search also looks for.
#[derive(Default)]
pub(super) struct Found {
    pub(super) near: Near,
    /// The same words for the answer.
    pub(super) similar: Vec<SimilarWords>,
    /// The search with words that were run together taken apart.
    pub(super) apart: Option<SearchRequest>,
}

struct Candidate {
    stem: String,
    word: String,
    cost: f32,
    /// Lower is better. For one that was not counted with the filter, the best it can be.
    rank: f32,
}

/// What it costs to get from `typed` to `near`.
fn cost(typed: &[u8], near: &[u8]) -> f32 {
    let single = |w: &[u8], i: usize| {
        let is_double = (i > 0 && w[i - 1] == w[i]) || w.get(i + 1) == Some(&w[i]);
        if is_double {
            LIKELY
        } else {
            1.0
        }
    };
    let (n, m) = (typed.len(), near.len());
    let mut d = vec![vec![0.0f32; m + 1]; n + 1];
    for i in 1..=n {
        d[i][0] = d[i - 1][0] + single(typed, i - 1);
    }
    for j in 1..=m {
        d[0][j] = d[0][j - 1] + single(near, j - 1);
    }
    for i in 1..=n {
        for j in 1..=m {
            let change = if typed[i - 1] == near[j - 1] { 0.0 } else { 1.0 };
            let mut best = (d[i - 1][j - 1] + change)
                .min(d[i - 1][j] + single(typed, i - 1))
                .min(d[i][j - 1] + single(near, j - 1));
            if i > 1 && j > 1 && typed[i - 1] == near[j - 2] && typed[i - 2] == near[j - 1] {
                best = best.min(d[i - 2][j - 2] + LIKELY);
            }
            d[i][j] = best;
        }
    }
    d[n][m]
}

/// How many documents have a stem, deleted ones and those that a filter leaves out included.
fn documents(parts: &[Part<'_>], stem: &str) -> u64 {
    let of = |part: &Part<'_>| {
        let saved = part.segments.iter().filter_map(|s| s.dict().lookup_term(stem));
        saved.map(|(_, m)| u64::from(m.df)).sum::<u64>() + u64::from(part.l0.term_df(stem))
    };
    parts.iter().map(of).sum()
}

/// Whether some document has `word` in just this form. `apparal` has the stem of `apparent`, but can be in none.
fn is_written(parts: &[Part<'_>], word: &str) -> bool {
    parts.iter().any(|p| {
        p.segments.iter().any(|s| s.infix().lookup(word.as_bytes()).is_some())
            || p.l0.has_word(word)
    })
}

/// The words of a search that can find near ones: not those left out, in quotes or cut.
fn plain_words<'a>(query: &'a QueryKind) -> Vec<&'a String> {
    let mut lists = Vec::new();
    no_hits::parts_of(query, &mut lists);
    let words = |list: &'a QueryKind| match list {
        QueryKind::Terms { terms, .. } => &terms[..],
        _ => &[],
    };
    lists.into_iter().flat_map(words).collect()
}

/// Counts documents that a filter allows.
struct Counts<'a> {
    parts: &'a [Part<'a>],
    filter: &'a FilterSpec,
    /// For each segment of each index, the documents that it allows.
    allowed: OnceCell<Vec<Vec<RoaringBitmap>>>,
}

impl Counts<'_> {
    /// In about how many documents in segments a stem is.
    fn in_segments(&self, stem: &str) -> u64 {
        let allowed = self.allowed.get_or_init(|| {
            let of = |part: &Part<'_>| {
                let ticks = Ticks::new(part.clock);
                let segments = part.segments.iter().zip(part.tombstones);
                segments.map(|(s, gone)| complete::allowed(s, self.filter, gone, &ticks)).collect()
            };
            self.parts.iter().map(of).collect()
        });
        let segments = self.parts.iter().flat_map(|part| part.segments);
        let found = segments.zip(allowed.iter().flatten()).filter_map(|(seg, allowed)| {
            let (_, word) = seg.dict().lookup_term(stem)?;
            Some(complete::count(seg, allowed, word).0.ceil() as u64)
        });
        found.sum()
    }

    /// In how many documents in memory each of the stems is, which are in order.
    fn in_memory(&self, stems: &[String]) -> KeyedMap<String, u64> {
        let mut counts = KeyedMap::default();
        for part in self.parts {
            for (stem, n, _) in complete::in_memory(0, part, self.filter, &[], stems) {
                *counts.entry(stem).or_default() += n as u64;
            }
        }
        counts
    }
}

/// The two words of one that was run together, where documents have them side by side.
fn apart(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    filter: &FilterSpec,
    word: &str,
) -> io::Result<Option<[String; 2]>> {
    let analyzer = Analyzer::new(schema.language);
    let having = |w: &str| documents(parts, &analyzer.stem_owned(w));
    let of = |at: usize| (having(&word[..at]).min(having(&word[at..])), at);
    let Some((docs, at)) = (3..=word.len().saturating_sub(3)).map(of).max() else {
        return Ok(None);
    };
    if docs < BESIDE {
        return Ok(None);
    }
    let two = [word[..at].to_owned(), word[at..].to_owned()];
    let phrase = SearchRequest {
        query: QueryKind::Phrase {
            terms: two.to_vec(),
            slop: 0,
            open_start: false,
            open_end: false,
            field_mask: FieldMask::All,
            highlight: false,
        },
        filter: filter.clone(),
        need_exact_total: true,
        limit: 1,
        ..SearchRequest::default()
    };
    let found = search_parts(parts, schema, &phrase, false, false)?;
    Ok((found.total_hits >= BESIDE).then_some(two))
}

/// The best words near `word`, which `typed` documents have. `fewest` documents have each.
fn nearest(
    parts: &[Part<'_>],
    analyzer: Analyzer,
    counts: &Counts<'_>,
    word: &str,
    taken: &[String],
    (fewest, most): (u64, f32),
) -> Vec<Candidate> {
    let mut found: BTreeMap<String, (String, f32)> = BTreeMap::new();
    for w in near_words(parts, word, if word.len() >= TWO_EDITS { 2 } else { 1 }) {
        let stem = analyzer.stem_owned(&w);
        if taken.contains(&stem) || documents(parts, &stem) < fewest {
            continue;
        }
        let cost = cost(word.as_bytes(), w.as_bytes());
        if cost <= most && found.get(&stem).is_none_or(|(_, best)| cost < *best) {
            found.insert(stem, (w, cost));
        }
    }
    let is_filtered = !counts.filter.is_empty();
    let stems: Vec<String> = found.keys().filter(|_| is_filtered).cloned().collect();
    let in_memory = counts.in_memory(&stems);
    // Of those that cost the same, the most common first.
    let rank = |cost: f32, docs: u64| cost - 0.001 * (docs.max(1) as f32).log10();
    let candidate = |(stem, (word, cost)): (String, (String, f32))| {
        let rank = rank(cost, documents(parts, &stem));
        Candidate { stem, word, cost, rank }
    };
    let mut left: Vec<Candidate> = found.into_iter().map(candidate).collect();
    left.sort_by(|a, b| a.rank.total_cmp(&b.rank));
    let mut best: Vec<Candidate> = Vec::new();
    for mut c in left {
        if best.get(MOST_NEAR - 1).is_some_and(|last| last.rank <= c.rank) {
            break;
        }
        if is_filtered {
            let docs =
                counts.in_segments(&c.stem) + in_memory.get(&c.stem).copied().unwrap_or_default();
            if docs == 0 {
                continue;
            }
            c.rank = rank(c.cost, docs);
        }
        best.insert(best.partition_point(|b| b.rank <= c.rank), c);
    }
    best.truncate(MOST_NEAR);
    best
}

/// What `req` also looks for.
pub(super) fn find(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    req: &SearchRequest,
) -> io::Result<Found> {
    let analyzer = Analyzer::new(schema.language);
    let having = |w: &str| documents(parts, &analyzer.stem_owned(w));
    let all = parts.iter().map(|p| super::documents(p.segments, p.l0)).sum::<usize>() as u64;
    let rare = RARE.max(all / SHARE);
    let typed = plain_words(&req.query);
    let words: Vec<String> = typed.iter().map(|w| lowercase(w)).collect();
    let mut taken: Vec<String> = words.iter().map(|w| analyzer.stem_owned(w)).collect();
    taken.extend(req.exclude_terms.iter().map(|w| analyzer.stem_owned(w)));
    let is_plain = matches!(req.query, QueryKind::Terms { .. });
    let mut out = Found::default();
    let mut accents = Accents::default();
    let mut split: Vec<(&String, [String; 2])> = Vec::new();
    let mut joined: Vec<String> = Vec::new();
    for (typed, two) in typed.windows(2).zip(words.windows(2)).filter(|_| is_plain) {
        let one = two.concat();
        if joined.len() == MOST_WORDS {
            break;
        }
        if typed.iter().any(|w| w.len() > MAX_WORD_BYTES)
            || joined.contains(&one)
            || two.iter().all(|w| having(w) >= rare)
        {
            continue;
        }
        let stem = analyzer.stem_owned(&one);
        if documents(parts, &stem) == 0 {
            continue;
        }
        for w in two {
            out.near.entry(w.clone()).or_default().push((stem.clone(), EDIT));
        }
        joined.push(one.clone());
        if let Some(similar) = shown(parts, schema, &req.filter, &one, one.clone(), &mut accents)? {
            let word = typed.iter().map(|w| w.to_lowercase()).collect::<Vec<_>>().join(" ");
            out.similar.push(SimilarWords { word, similar: vec![similar] });
        }
    }
    let counts = Counts { parts, filter: &req.filter, allowed: OnceCell::new() };
    let is_alone = words.len() == 1;
    let mut looked_for: Vec<&String> = Vec::new();
    for (typed, word) in typed.iter().zip(&words) {
        if typed.len() > MAX_WORD_BYTES
            || !can_be_typo(word, ONE_EDIT)
            || looked_for.contains(&word)
        {
            continue;
        }
        let docs = match having(word) {
            n if n >= rare && !is_written(parts, word) => 0,
            n => n,
        };
        // Its owner knows a word with synonyms.
        if docs >= rare || schema.synonyms.has(word) {
            continue;
        }
        if looked_for.len() == MOST_WORDS {
            break;
        }
        looked_for.push(word);
        if docs == 0 && is_plain {
            if let Some(two) = apart(parts, schema, &req.filter, word)? {
                let similar = vec![two.join(" ")];
                out.similar.push(SimilarWords { word: typed.to_lowercase(), similar });
                split.push((word, two));
                continue;
            }
        }
        let is_short = is_alone && word.len() <= SHORT;
        let fewest = if is_short { SHORT_DOCS.min(all / SHORT_SHARE) } else { 0 };
        let most = if is_alone { ALONE * word.len() as f32 } else { f32::MAX };
        let limits = (fewest.max(docs * MORE), most);
        let best = nearest(parts, analyzer, &counts, word, &taken, limits);
        if best.is_empty() {
            continue;
        }
        let first = if is_alone && docs > 0 { BELOW } else { 1.0 };
        let near = out.near.entry(word.clone()).or_default();
        let mut similar = Vec::new();
        for (i, c) in best.into_iter().enumerate() {
            near.push((c.stem, first * EDIT.powf(c.cost) * PLACE.powi(i as i32)));
            similar.extend(shown(parts, schema, &req.filter, word, c.word, &mut accents)?);
        }
        if !similar.is_empty() {
            out.similar.push(SimilarWords { word: typed.to_lowercase(), similar });
        }
    }
    if !split.is_empty() {
        let mut req = req.clone();
        if let QueryKind::Terms { terms, .. } = &mut req.query {
            let split = |t: &String| match split.iter().find(|(w, _)| **w == lowercase(t)) {
                Some((_, two)) => two.to_vec(),
                None => vec![t.clone()],
            };
            *terms = terms.iter().flat_map(split).collect();
        }
        out.apart = Some(req);
    }
    Ok(out)
}

/// How usual accents are in the documents that were read for a search.
#[derive(Default)]
struct Accents {
    read: usize,
    found: usize,
}

impl Accents {
    fn read(&mut self, doc: &DocInput) {
        let mut indexed = String::new();
        let mut has_accent = |c: char| {
            indexed.clear();
            push_indexed(&mut indexed, c);
            !c.to_lowercase().eq(indexed.chars())
        };
        for text in [&doc.title, &doc.code, &doc.body] {
            let start = text.char_indices().take_while(|&(at, _)| at < ENOUGH_READ);
            self.read += text.len().min(ENOUGH_READ);
            self.found += start.filter(|&(_, c)| !c.is_ascii() && has_accent(c)).count();
        }
    }

    fn are_rare(&self) -> bool {
        self.read >= ENOUGH_READ && self.found < self.read / ACCENT_SHARE
    }
}

/// A near word as the documents that the filter allows write it. The index knows one form of it, which
/// only others may have, and no accents. Without a filter every search may show that form, so where
/// accents are rare no document is read for it. A document can be long.
fn shown(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    filter: &FilterSpec,
    word: &str,
    near: String,
    accents: &mut Accents,
) -> io::Result<Option<String>> {
    if filter.is_empty() && accents.are_rare() && is_written(parts, &near) {
        return Ok(Some(near));
    }
    let query = QueryKind::Terms {
        terms: vec![near.clone()],
        require_all: true,
        field_mask: FieldMask::All,
        highlight: false,
    };
    let c = Correction { word: word.to_owned(), taken_for: near };
    let read = |doc: &DocInput| accents.read(doc);
    let seen = as_documents_write_it(parts, schema, filter, query, &c, true, read)?;
    Ok(seen.or_else(|| filter.is_empty().then_some(c.taken_for)))
}

//! The synonyms of an index, with a table from each word to its groups that is made when the settings are
//! read. A search looks its words up there, however many groups there are.

use crate::analyzer::{is_cjk_compound, lowercase, Analyzer};
use crate::keyed::{hash_of, KeyedMap, KeyedSet, KeyedState};
use serde::{Deserialize, Deserializer, Serialize};
use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

// Equal settings have equal tables, even when they were opened separately.
static WORDS: LazyLock<KeyedState> = LazyLock::new(KeyedState::default);

/// Words that one word can stand for, in all of its groups together.
pub(crate) const MAX_SYNONYMS: usize = 1_024;
/// Up to so many words, comparing each with all is faster than a set.
const FEW: usize = 32;

/// Groups of words that a search takes for each other. Made with `into` from the lists of words.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(into = "Vec<Vec<String>>")]
pub struct Synonyms {
    table: Option<Arc<Table>>,
    /// Lowercase words whose 1-hop synonyms were already expanded during query normalization;
    /// skipped by `groups_with` so downstream planning never chains a second hop while leaving
    /// unrelated synonym groups intact.
    #[serde(skip)]
    skip: Option<Arc<KeyedSet<String>>>,
}

impl PartialEq for Synonyms {
    fn eq(&self, other: &Self) -> bool {
        self.table == other.table
    }
}

impl Eq for Synonyms {}

#[derive(Debug, PartialEq, Eq)]
struct Table {
    /// All words in search form, in the order of the settings.
    text: String,
    /// Byte offsets of words, and word offsets of groups. Both include the end.
    words: Vec<usize>,
    groups: Vec<usize>,
    /// Original spellings only where they differ, for writing the settings back.
    original: Vec<(usize, String)>,
    /// Sorted by the hash of a word, then by group. Check the word itself before using a group.
    lookup: Vec<(u64, usize)>,
    /// Whether any synonym group contains a multi-bigram CJK compound (such as `"한국어"`).
    has_cjk_compound: bool,
    /// Per-group flag indicating whether group `n` contains at least one multi-bigram CJK compound.
    group_has_cjk_compound: Vec<bool>,
}

impl Table {
    fn word(&self, i: usize) -> &str {
        &self.text[self.words[i]..self.words[i + 1]]
    }

    fn group(&self, n: usize) -> impl Iterator<Item = &str> {
        (self.groups[n]..self.groups[n + 1]).map(|i| self.word(i))
    }
}

impl From<Vec<Vec<String>>> for Synonyms {
    fn from(groups: Vec<Vec<String>>) -> Self {
        Self::build(groups)
    }
}

// A word without escapes can come straight from the settings, without a String of its own.
#[derive(Deserialize)]
struct Word<'a>(#[serde(borrow)] Cow<'a, str>);

impl AsRef<str> for Word<'_> {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for Synonyms {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Vec::<Vec<Word<'de>>>::deserialize(d).map(Self::build)
    }
}

impl Synonyms {
    fn build(groups: Vec<Vec<impl AsRef<str>>>) -> Self {
        if groups.is_empty() {
            return Self::default();
        }
        let count = groups.iter().map(Vec::len).sum::<usize>();
        let bytes = groups.iter().flatten().map(|s| s.as_ref().len()).sum();
        let mut table = Table {
            text: String::with_capacity(bytes),
            words: Vec::with_capacity(count + 1),
            groups: Vec::with_capacity(groups.len() + 1),
            original: Vec::new(),
            lookup: Vec::with_capacity(count),
            has_cjk_compound: false,
            group_has_cjk_compound: vec![false; groups.len()],
        };
        for (n, group) in groups.into_iter().enumerate() {
            table.groups.push(table.words.len());
            for word in group {
                let word = word.as_ref();
                let start = table.text.len();
                if word.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase()) {
                    table.text.push_str(word);
                } else {
                    let folded = lowercase(word);
                    if is_cjk_compound(&folded) {
                        table.has_cjk_compound = true;
                        table.group_has_cjk_compound[n] = true;
                    }
                    table.text.push_str(&folded);
                    if &table.text[start..] != word {
                        table.original.push((table.words.len(), word.to_owned()));
                    }
                }
                table.words.push(start);
                table.lookup.push((hash_of(&WORDS, &table.text.as_bytes()[start..]), n));
            }
        }
        table.groups.push(count);
        table.words.push(table.text.len());
        crate::sort::unstable(&mut table.lookup);
        table.lookup.dedup();
        Self { table: Some(Arc::new(table)), skip: None }
    }
}

impl From<Synonyms> for Vec<Vec<String>> {
    fn from(synonyms: Synonyms) -> Self {
        synonyms.groups()
    }
}

impl Synonyms {
    pub fn is_empty(&self) -> bool {
        self.table.is_none()
    }

    /// A search makes a list of the synonyms of each of its words.
    pub(crate) fn check(&self) -> Result<(), String> {
        let Some(t) = self.table.as_deref() else { return Ok(()) };
        let len = |n: usize| t.groups[n + 1] - t.groups[n];
        for of_word in t.lookup.chunk_by(|a, b| a.0 == b.0) {
            if of_word.iter().map(|&(_, n)| len(n)).sum::<usize>() > MAX_SYNONYMS {
                let n = of_word[0].1;
                return Err(format!(
                    "`synonyms` gives a word more than {MAX_SYNONYMS} others; the first one in group {} has them",
                    n + 1
                ));
            }
        }
        Ok(())
    }

    /// The groups as they are in the settings.
    pub fn groups(&self) -> Vec<Vec<String>> {
        let Some(t) = self.table.as_deref() else { return Vec::new() };
        let mut original = t.original.iter().peekable();
        t.groups
            .windows(2)
            .map(|pair| {
                (pair[0]..pair[1])
                    .map(|i| {
                        original
                            .next_if(|(at, _)| *at == i)
                            .map_or_else(|| t.word(i).to_owned(), |(_, w)| w.clone())
                    })
                    .collect()
            })
            .collect()
    }

    /// Returns a cheap clone sharing the synonym table that skips lookup for `skip` words
    /// (already expanded during query normalization), leaving all other synonym groups active.
    pub(crate) fn without_words(&self, skip: KeyedSet<String>) -> Self {
        Self { table: self.table.clone(), skip: (!skip.is_empty()).then(|| Arc::new(skip)) }
    }

    /// The words of each group that has `word`, which is in lowercase and is one of them.
    fn groups_with<'a>(&'a self, word: &'a str) -> impl Iterator<Item = &'a str> {
        let suppressed = self.skip.as_deref().is_some_and(|s| s.contains(word));
        self.groups_with_raw(word, !suppressed)
    }

    #[inline]
    fn groups_with_raw<'a>(&'a self, word: &'a str, active: bool) -> impl Iterator<Item = &'a str> {
        self.table.iter().filter(move |_| active).flat_map(move |table| {
            let hash = hash_of(&WORDS, word.as_bytes());
            let start = table.lookup.partition_point(|&(h, _)| h < hash);
            table.lookup[start..]
                .iter()
                .take_while(move |&&(h, _)| h == hash)
                .filter(move |&&(_, n)| table.group(n).any(|w| w == word))
                .flat_map(|&(_, n)| table.group(n))
        })
    }

    /// Whether any configured synonym group contains a multi-bigram CJK compound.
    #[inline]
    pub(crate) fn has_cjk_compounds(&self) -> bool {
        self.table.as_deref().is_some_and(|t| t.has_cjk_compound)
    }

    /// Whether `word` (in lowercase) belongs to at least one synonym group containing a
    /// multi-bigram CJK compound, checked in O(1) for groups without CJK compounds.
    pub(crate) fn has_compound_in_group(&self, word: &str) -> bool {
        let Some(table) = self.table.as_deref().filter(|t| t.has_cjk_compound) else {
            return false;
        };
        if self.skip.as_deref().is_some_and(|s| s.contains(word)) {
            return false;
        }
        let hash = hash_of(&WORDS, word.as_bytes());
        let start = table.lookup.partition_point(|&(h, _)| h < hash);
        table.lookup[start..]
            .iter()
            .take_while(|&&(h, _)| h == hash)
            .any(|&(_, n)| table.group_has_cjk_compound[n] && table.group(n).any(|w| w == word))
    }

    /// Whether `word`, which is in lowercase, has another word beside it in a group.
    pub(crate) fn has(&self, word: &str) -> bool {
        self.groups_with(word).any(|other| other != word)
    }

    /// `word`, which is in lowercase, followed by its distinct synonyms in search form.
    pub(crate) fn words(&self, word: &str) -> Vec<String> {
        let others = self.groups_with(word).filter(|other| *other != word);
        each_once(std::iter::once(word).chain(others).map(str::to_owned))
    }

    /// The stems of `word`, which is in lowercase, and of its single-token synonyms, each once and
    /// its own first. Multi-bigram CJK compounds are expanded into contiguous phrases by query
    /// normalization rather than looked up as unindexed whole-run stems.
    pub(crate) fn stems(&self, word: &str, analyzer: Analyzer) -> Vec<String> {
        let others =
            self.groups_with(word).filter(|other| *other != word && !is_cjk_compound(other));
        each_once(std::iter::once(word).chain(others).map(|w| analyzer.stem_lower(w).into_owned()))
    }

    /// Like `stems`, ignoring `skip` suppression. Used only for the user-typed tail token of a
    /// compound `Prefix { prefer_exact: true }` node, which normalization never expands on its own
    /// even when the same spelling was emitted by a whole-compound synonym elsewhere in the query.
    pub(crate) fn stems_unsuppressed(&self, word: &str, analyzer: Analyzer) -> Vec<String> {
        let others = self
            .groups_with_raw(word, true)
            .filter(|other| *other != word && !is_cjk_compound(other));
        each_once(std::iter::once(word).chain(others).map(|w| analyzer.stem_lower(w).into_owned()))
    }
}

/// The words in their order, without those that came before.
pub(crate) fn each_once(words: impl Iterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: Option<KeyedSet<String>> = None;
    for word in words {
        if let Some(set) = &mut seen {
            if !set.contains(&word) {
                set.insert(word.clone());
                out.push(word);
            }
        } else {
            if !out.contains(&word) {
                out.push(word);
            }
            if out.len() > FEW {
                seen = Some(out.iter().cloned().collect());
            }
        }
    }
    out
}

/// Where words are in a list.
pub(crate) enum Places<'a> {
    Few(&'a [String]),
    Many(KeyedMap<&'a str, usize>),
}

impl<'a> Places<'a> {
    pub(crate) fn of(words: &'a [String]) -> Self {
        if words.len() <= FEW {
            return Self::Few(words);
        }
        let mut places = KeyedMap::default();
        for (n, word) in words.iter().enumerate() {
            places.entry(&**word).or_insert(n);
        }
        Self::Many(places)
    }

    /// The first place of a word.
    pub(crate) fn find(&self, word: &str) -> Option<usize> {
        match self {
            Self::Few(words) => words.iter().position(|other| other == word),
            Self::Many(places) => places.get(word).copied(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{each_once, Places, Synonyms, MAX_SYNONYMS};
    use crate::analyzer::{lowercase, Analyzer};
    use crate::schema::IndexSchema;
    use crate::StemmerMode;
    use std::time::Instant;

    /// What the table must find, from the groups alone.
    fn expected(groups: &[Vec<String>], word: &str, analyzer: Analyzer) -> Vec<String> {
        let mut out = vec![analyzer.stem_owned(word)];
        for group in groups.iter().filter(|g| g.iter().any(|w| lowercase(w) == word)) {
            for stem in group.iter().map(|w| analyzer.stem_owned(w)) {
                if !out.contains(&stem) {
                    out.push(stem);
                }
            }
        }
        out
    }

    #[test]
    fn the_table_finds_what_a_look_at_each_group_finds() {
        let words =
            ["Leave", "leaves", "Holiday", "holiday", "Café", "vacation", "x1", "", "time off"];
        let mut state = 5u64;
        let mut below = |n: usize| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            (state >> 33) as usize % n
        };
        for analyzer in [StemmerMode::English, StemmerMode::None].map(Analyzer::new) {
            for _ in 0..300 {
                let mut word = |_| match below(3) {
                    0 => format!("word{}", below(60)),
                    _ => words[below(words.len())].to_owned(),
                };
                let groups: Vec<Vec<String>> =
                    [0, 1, 2, 5, 70].map(|n| (0..n).map(&mut word).collect()).into();
                let synonyms = Synonyms::from(groups.clone());
                assert_eq!(synonyms.groups(), groups);
                let json = serde_json::to_string(&synonyms).unwrap();
                assert_eq!(json, serde_json::to_string(&groups).unwrap());
                assert_eq!(serde_json::from_str::<Synonyms>(&json).unwrap(), synonyms);
                let numbered = (0..70).map(|n| format!("word{n}"));
                for word in words.iter().map(|w| lowercase(w)).chain(numbered) {
                    let want = expected(&groups, &word, analyzer);
                    assert_eq!(synonyms.stems(&word, analyzer), want, "{word}");
                    let others = groups.iter().filter(|g| g.iter().any(|w| lowercase(w) == word));
                    let has = others.flatten().any(|w| lowercase(w) != word);
                    assert_eq!(synonyms.has(&word), has, "{word}");
                }
            }
        }
        assert!(Synonyms::from(Vec::new()).is_empty());
    }

    /// A group can have as many words as the settings hold. Comparing each with all would take minutes here.
    #[test]
    fn a_large_group_takes_no_longer_for_each_word() {
        let group: Vec<String> = (0..200_000).map(|n| format!("w{n}k")).collect();
        let started = Instant::now();
        let synonyms = Synonyms::from(vec![group.clone(), group.clone()]);
        let stems = synonyms.stems("w7k", Analyzer::new(StemmerMode::None));
        assert_eq!((stems.len(), &*stems[0]), (group.len(), "w7k"));
        assert_eq!(each_once(stems.iter().chain(&stems).cloned()), stems);
        let twice = [&stems[..], &stems].concat();
        let places = Places::of(&twice);
        assert!(twice.iter().zip(0..).all(|(w, n)| places.find(w) == Some(n % stems.len())));
        assert_eq!((places.find("x"), Places::of(&twice[..2]).find("w0k")), (None, Some(1)));
        assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
    }

    #[test]
    fn a_word_has_so_many_synonyms() {
        let words = |n: usize, of: &str| -> Vec<String> {
            (1..n).map(|i| format!("{of}{i}")).chain(["Mug".to_owned()]).collect()
        };
        let check = |groups| {
            let schema = IndexSchema { synonyms: Synonyms::from(groups), ..Default::default() };
            schema.validate()
        };
        assert_eq!(check(vec![words(MAX_SYNONYMS, "a"), vec!["cup".into(), "can".into()]]), Ok(()));
        let half = MAX_SYNONYMS / 2;
        assert_eq!(check(vec![words(half, "a"), words(half, "b")]), Ok(()));
        for groups in [
            vec![Vec::new(), words(MAX_SYNONYMS + 1, "a")],
            vec![words(half, "a"), words(half + 1, "b")],
        ] {
            assert!(check(groups).unwrap_err().contains("`synonyms` gives a word more than 1024"));
        }
    }
}

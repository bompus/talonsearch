use crate::analyzer::{cjk_expanded_len, is_cjk_compound, lowercase};
use crate::clock::{Clock, Deadline};
use crate::combined;
use crate::keyed::KeyedSet;
use crate::mapping::{try_parse_extra, DocMapper};
use crate::own::{After, Few, FieldCounts, OwnCount, OwnFilter, OwnSort};
use crate::parser::request_of;
use crate::text_query;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const MAX_SEARCH_LIMIT: usize = 1000;
pub const MAX_SEARCH_OFFSET: usize = 10_000;
pub const DEFAULT_GROUP_LIMIT: usize = 1;
pub const MAX_GROUP_LIMIT: usize = 10;
pub const MAX_COMPLETIONS: usize = 20;
/// Words or substrings in one search, excluded words included.
pub const MAX_QUERY_WORDS: usize = 1024;
/// Bytes in the text of a search: enough for `MAX_QUERY_WORDS` words of 255 bytes with spaces between.
pub const MAX_QUERY_BYTES: usize = 256 * MAX_QUERY_WORDS;
/// Words in one phrase. Each is checked in every document that has all of them.
pub const MAX_PHRASE_WORDS: usize = 256;
/// Substrings that one search can require together. The documents of each are read in full.
pub const MAX_REQUIRED_SUBSTRINGS: usize = 64;
/// Bytes in `highlight_pre` or `highlight_post`, which are written around every highlighted word.
pub const MAX_HIGHLIGHT_TAG_BYTES: usize = 1024;

pub fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// The error for a filter that names the tenant without saying which. Reading it as "no filter"
/// would search every tenant when a caller's variable is empty.
pub fn missing_tenant(key: &str) -> String {
    format!("filter `{key}` has no value; leave the key out to cover every tenant")
}

/// A document as the engine has it. Its JSON is that of the log; [`DocMapper`] reads and writes what a
/// caller sees.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocInput {
    pub id: u64,
    #[serde(default)]
    pub tenant_id: u32,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub year: u32,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub heading: String,
    #[serde(default)]
    pub body: String,
    /// The caller's ID when it is a text (`id` holds its hash); empty otherwise.
    #[serde(skip)]
    pub key: String,
    /// JSON object of the fields that the others do not give back as they were sent; empty when there are none.
    #[serde(skip)]
    pub extra: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldMask {
    #[default]
    All,
    TitleAndCode,
    Title,
    Heading,
    Code,
    #[serde(rename = "text")]
    Body,
}

impl FieldMask {
    /// Whether only words of titles and codes can match. The word lists keep the two together.
    pub(crate) fn is_title_or_code(self) -> bool {
        matches!(self, Self::TitleAndCode | Self::Title | Self::Code)
    }

    /// Whether a word at `position`, stored as `(position << 2) | field`, is in these fields.
    #[inline]
    pub(crate) fn has(self, position: u32) -> bool {
        let field = position & 3;
        match self {
            Self::All => true,
            Self::TitleAndCode => field < 2,
            Self::Title => field == 0,
            Self::Code => field == 1,
            Self::Body => field == 2,
            Self::Heading => field == 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortBy {
    #[default]
    Relevance,
    YearDesc,
    YearAsc,
    IdAsc,
    IdDesc,
}

/// How much a word counts by where it is found.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FieldWeights {
    pub title: f32,
    pub code: f32,
    pub body: f32,
    pub heading: f32,
}

impl Default for FieldWeights {
    fn default() -> Self {
        Self { title: 3.0, code: 2.5, body: 1.0, heading: 2.75 }
    }
}

impl FieldWeights {
    #[inline]
    #[must_use]
    pub fn sanitized(self) -> Self {
        let clean = |v: f32| if v.is_finite() && v > 0.0 { v } else { 0.0 };
        Self {
            title: clean(self.title),
            code: clean(self.code),
            body: clean(self.body),
            heading: clean(self.heading),
        }
    }

    /// Whether the field of a word at `position`, stored as `(position << 2) | field`, counts.
    #[inline]
    pub(crate) fn has(self, position: u32) -> bool {
        match position & 3 {
            0 => self.title > 0.0,
            1 => self.code > 0.0,
            2 => self.body > 0.0,
            _ => self.heading > 0.0,
        }
    }
}

/// Positive and negative primary document-ID constraints (`id` / `text_id`), boxed behind
/// `Option<Box<IdFilter>>` on [`FilterSpec`] so searches without ID filters pay zero extra copy/hash cost.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct IdFilter {
    /// Positive primary-ID filter (engine `u64` IDs). `Some([])` matches nothing.
    pub ids: Option<Vec<u64>>,
    /// Excluded primary-ID filter (engine `u64` IDs).
    pub exclude_ids: Option<Vec<u64>>,
    /// Raw string keys for `ids` on `text_id` indexes (re-hashed per index in `SeveralIndexes`).
    pub id_keys: Option<Vec<String>>,
    /// Raw string keys for `exclude_ids` on `text_id` indexes.
    pub exclude_id_keys: Option<Vec<String>>,
}

/// Which documents a search looks at. [`DocMapper::read_filter`] makes it from the caller's names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct FilterSpec {
    pub tenant_id: Option<u32>,
    pub tenant_ids: Option<Vec<u32>>,
    pub status: Option<String>,
    pub statuses: Option<Vec<String>>,
    pub exclude_statuses: Option<Vec<String>>,
    pub category: Option<String>,
    pub categories: Option<Vec<String>>,
    pub exclude_categories: Option<Vec<String>>,
    pub year_min: Option<u32>,
    pub year_max: Option<u32>,
    /// Optional primary-ID (`id` / `text_id`) constraints. Crate-private so outside code
    /// can only set them through `id_filter_mut`, which keeps `ids_may_be_present` exact.
    pub(crate) id_filter: Option<Box<IdFilter>>,
    /// Conditions on the caller's own fields. [`DocMapper::read_filter`] makes them.
    pub own: Few<OwnFilter>,
    /// Disjunctive filter groups (`any` / `all`): each inner `Vec` is an `OR` group of branches,
    /// and every group must match (`AND` across groups and top-level predicates).
    /// Boxed to keep `FilterSpec` compact on the common non-OR filter path. Crate-private
    /// for the same reason as `id_filter`; add groups through `push_any_group` /
    /// `extend_any_groups`.
    #[expect(
        clippy::box_collection,
        reason = "boxed to keep FilterSpec compact on the common non-OR filter path"
    )]
    pub(crate) any: Option<Box<Vec<Vec<FilterSpec>>>>,
    /// Conservative discriminant: set by `id_filter_mut`, `push_any_group`, and
    /// `extend_any_groups`, so `false` proves there is no ID filter at the root or in any
    /// branch. `true` only means ID filters must be checked the slow way. Maintained only
    /// by `id_filter_mut`, `push_any_group`, and `extend_any_groups` (the sole writers of
    /// `id_filter` and `any`).
    pub(crate) ids_may_be_present: bool,
}

impl FilterSpec {
    /// Returns all disjunctive `OR` groups (empty slice when none).
    #[inline]
    pub fn any_groups(&self) -> &[Vec<FilterSpec>] {
        self.any.as_deref().map_or(&[], Vec::as_slice)
    }

    /// Whether this filter has at least one disjunctive group.
    #[inline]
    pub(crate) fn has_any(&self) -> bool {
        self.any.as_deref().is_some_and(|g| !g.is_empty())
    }

    /// Whether this filter may carry primary-ID constraints at the root or in any branch.
    /// `false` is exact (no ID filter anywhere); `true` is conservative.
    #[inline]
    pub(crate) fn may_have_ids(&self) -> bool {
        self.ids_may_be_present
    }

    /// Appends one disjunctive `OR` group of branches.
    pub fn push_any_group(&mut self, group: Vec<FilterSpec>) {
        self.ids_may_be_present = true;
        self.any.get_or_insert_with(|| Box::new(Vec::new())).push(group);
    }

    /// Appends several disjunctive `OR` groups.
    pub fn extend_any_groups(&mut self, groups: impl IntoIterator<Item = Vec<FilterSpec>>) {
        let mut iter = groups.into_iter().peekable();
        if iter.peek().is_some() {
            self.ids_may_be_present = true;
            self.any.get_or_insert_with(|| Box::new(Vec::new())).extend(iter);
        }
    }

    /// Whether every document matching this filter is constrained to an explicit customer
    /// (`tenant_id` or `tenant_ids`), either at root or via a non-empty conjunct group in `any`
    /// whose every branch recursively constrains a customer.
    #[inline]
    pub(crate) fn has_customer_filter(&self) -> bool {
        self.tenant_id.is_some()
            || self.tenant_ids.is_some()
            || (self.any.is_some() && any_has_customer_filter(self.any_groups()))
    }

    /// The customer, when the filter allows only one.
    pub(crate) fn one_customer(&self) -> Option<u32> {
        let top = self.tenant_id.or_else(|| {
            let (first, others) = self.tenant_ids.as_deref()?.split_first()?;
            others.iter().all(|t| t == first).then_some(*first)
        });
        if top.is_some() || self.any.is_none() {
            return top;
        }
        one_customer_in_any(self.any_groups())
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.has_only_own() && self.own.is_empty()
    }

    /// Whether this node itself has no built-in conditions (ignoring nested `any` groups).
    pub(crate) const fn has_only_own_local(&self) -> bool {
        self.tenant_id.is_none() && self.has_only_customer_and_own_local()
    }

    /// Whether this node itself has no built-in conditions besides `tenant_id` (ignoring `any`).
    pub(crate) const fn has_only_customer_and_own_local(&self) -> bool {
        self.id_filter.is_none() && self.has_only_customer_ids_and_own_local()
    }

    /// Whether this node itself has no built-in conditions besides `tenant_id` and `id_filter`
    /// (ignoring `any`).
    pub(crate) const fn has_only_customer_ids_and_own_local(&self) -> bool {
        self.tenant_ids.is_none()
            && self.status.is_none()
            && self.statuses.is_none()
            && self.exclude_statuses.is_none()
            && self.category.is_none()
            && self.categories.is_none()
            && self.exclude_categories.is_none()
            && self.year_min.is_none()
            && self.year_max.is_none()
    }

    /// Total number of primary-ID filter entries across this filter and nested `any` branches.
    #[inline]
    pub(crate) fn id_filter_len(&self) -> usize {
        let local = self.id_filter.as_deref().map_or(0, |idf| {
            let inc =
                idf.ids.as_ref().map_or(0, Vec::len).max(idf.id_keys.as_ref().map_or(0, Vec::len));
            let exc = idf
                .exclude_ids
                .as_ref()
                .map_or(0, Vec::len)
                .max(idf.exclude_id_keys.as_ref().map_or(0, Vec::len));
            inc.saturating_add(exc)
        });
        if self.any.is_none() {
            return local;
        }
        local.saturating_add(id_filter_len_in_any(self.any_groups()))
    }

    /// Whether every `ids` and `exclude_ids` slice in this filter (and nested `any` branches)
    /// is sorted in non-decreasing order.
    #[inline]
    pub(crate) fn ids_are_sorted(&self) -> bool {
        let local = self.id_filter.as_deref().is_none_or(|idf| {
            idf.ids.as_deref().is_none_or(<[u64]>::is_sorted)
                && idf.exclude_ids.as_deref().is_none_or(<[u64]>::is_sorted)
        });
        local && (self.any.is_none() || any_ids_are_sorted(self.any_groups()))
    }

    /// The primary-ID constraints, if any. Set them through [`FilterSpec::id_filter_mut`]
    /// so `may_have_ids` stays exact.
    #[inline]
    pub fn id_filter(&self) -> Option<&IdFilter> {
        self.id_filter.as_deref()
    }

    /// Returns a mutable reference to the boxed [`IdFilter`], allocating it if needed.
    pub fn id_filter_mut(&mut self) -> &mut IdFilter {
        self.ids_may_be_present = true;
        self.id_filter.get_or_insert_with(|| Box::new(IdFilter::default()))
    }

    /// Whether this filter constrains primary document IDs (at root or inside `any` branches).
    pub(crate) fn has_ids(&self) -> bool {
        self.has_ids_local() || self.any_groups().iter().any(|g| g.iter().any(Self::has_ids))
    }

    pub(crate) fn has_ids_local(&self) -> bool {
        self.id_filter.as_deref().is_some_and(|idf| {
            idf.ids.is_some() || idf.exclude_ids.as_ref().is_some_and(|v| !v.is_empty())
        })
    }

    /// Whether this node itself requires the segment's built-in `roaring.bin` bitmaps.
    pub(crate) const fn needs_roaring_local(&self) -> bool {
        self.tenant_id.is_some()
            || self.tenant_ids.is_some()
            || self.status.is_some()
            || self.statuses.is_some()
            || self.exclude_statuses.is_some()
            || self.category.is_some()
            || self.categories.is_some()
            || self.exclude_categories.is_some()
            || self.year_min.is_some()
            || self.year_max.is_some()
    }

    /// Whether this filter carries raw string ID keys that must be re-hashed per index in
    /// multi-index searches.
    pub(crate) fn has_id_keys(&self) -> bool {
        self.id_filter
            .as_deref()
            .is_some_and(|idf| idf.id_keys.is_some() || idf.exclude_id_keys.is_some())
            || self.any_groups().iter().any(|g| g.iter().any(Self::has_id_keys))
    }

    /// Re-hashes `text_id` filter keys for an index with `key`.
    pub(crate) fn with_id_key(&self, key: crate::id_key::IdKey) -> std::borrow::Cow<'_, Self> {
        if !self.has_id_keys() {
            return std::borrow::Cow::Borrowed(self);
        }
        let hash = |keys: &[String]| {
            let mut ids: Vec<u64> = keys.iter().map(|k| key.number_of(k)).collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        };
        let mut rehashed = self.clone();
        if let Some(ref mut idf) = rehashed.id_filter {
            if let Some(ref keys) = idf.id_keys {
                idf.ids = Some(hash(keys));
            }
            if let Some(ref keys) = idf.exclude_id_keys {
                idf.exclude_ids = Some(hash(keys));
            }
        }
        if let Some(ref mut groups) = rehashed.any {
            for group in groups.iter_mut() {
                for branch in group {
                    if branch.has_id_keys() {
                        *branch = branch.with_id_key(key).into_owned();
                    }
                }
            }
        }
        std::borrow::Cow::Owned(rehashed)
    }

    /// Whether it has no conditions but those on own fields (including nested `any` groups).
    pub(crate) fn has_only_own(&self) -> bool {
        self.has_only_own_local() && !self.has_any()
    }

    /// Whether it has no conditions but `tenant_id` and those on own fields (no `any` groups).
    pub(crate) fn has_only_customer_and_own(&self) -> bool {
        self.has_only_customer_and_own_local() && !self.has_any()
    }

    /// Whether any part of this filter (top-level or nested inside `any`) needs segment roaring maps.
    pub(crate) fn needs_roaring(&self) -> bool {
        self.needs_roaring_local() || (self.any.is_some() && any_needs_roaring(self.any_groups()))
    }

    /// Checks all own-field filters (root and nested `any` branches) against `fields`.
    pub(crate) fn check_own_fields(&self, fields: &crate::own::OwnFields) -> Result<(), String> {
        fields.check(&self.own)?;
        for group in self.any_groups() {
            for branch in group {
                branch.check_own_fields(fields)?;
            }
        }
        Ok(())
    }

    /// Whether any own-field predicate in this filter tree matches `pred`.
    #[inline]
    pub(crate) fn has_own_matching(&self, pred: &impl Fn(&OwnFilter) -> bool) -> bool {
        self.own.iter().any(pred)
            || (self.any.is_some() && any_has_own_matching(self.any_groups(), pred))
    }

    /// Returns a copy of this filter with all own-field predicates matching `drop_pred` removed.
    /// Any disjunctive group containing a branch that becomes empty (unconstrained) is satisfied
    /// for all documents and dropped, preserving all other predicates and customer restrictions.
    pub(crate) fn without_own_matching(&self, drop_pred: &impl Fn(&OwnFilter) -> bool) -> Self {
        let own = self.own.iter().filter(|f| !drop_pred(f)).cloned().collect();
        let any = self.any.as_deref().and_then(|groups| {
            let mut kept = Vec::new();
            for group in groups {
                let mut next_group = Vec::with_capacity(group.len());
                let mut tautology = false;
                for branch in group {
                    let stripped = branch.without_own_matching(drop_pred);
                    if stripped.is_empty() {
                        tautology = true;
                        break;
                    }
                    next_group.push(stripped);
                }
                // Preserve an empty disjunction (unsatisfiable) when no branch became a tautology,
                // so facet widening never turns a zero-branch Rust group into match-all.
                if !tautology {
                    kept.push(next_group);
                }
            }
            (!kept.is_empty()).then(|| Box::new(kept))
        });
        Self { own, any, ..self.clone() }
    }

    /// Steps of a search to look for the values of a document in the lists of this filter.
    pub(crate) fn steps(&self) -> u32 {
        let texts =
            [&self.statuses, &self.exclude_statuses, &self.categories, &self.exclude_categories];
        let texts = texts.into_iter().flatten().map(Vec::len).sum::<usize>();
        let values = texts + self.tenant_ids.as_ref().map_or(0, Vec::len);
        let any_steps = if self.any.is_some() { steps_in_any(self.any_groups()) } else { 0 };
        1 + (values / 256) as u32 + self.own.iter().map(OwnFilter::steps).sum::<u32>() + any_steps
    }

    /// Evaluates every predicate in this `FilterSpec` against a single document. One with extra fields that
    /// cannot be read passes no condition on own fields, also not an exclusion.
    pub fn matches_doc(&self, doc: &DocInput) -> bool {
        self.matches_built_in(doc)
            && (self.own.is_empty()
                || try_parse_extra(&doc.extra)
                    .is_some_and(|extra| self.own.iter().all(|own| own.passes(&extra))))
            && (self.any.is_none() || matches_any_groups(self.any_groups(), doc))
    }

    /// The same without the conditions on own fields.
    #[inline]
    pub(crate) fn matches_built_in(&self, doc: &DocInput) -> bool {
        if let Some(ref idf) = self.id_filter {
            if !matches_id_filter(idf, doc.id) {
                return false;
            }
        }
        self.matches_built_in_without_ids(doc)
    }

    /// Built-in conditions excluding `id_filter` (used by `TableFilter` after pre-resolving IDs).
    #[inline]
    pub(crate) fn matches_built_in_without_ids(&self, doc: &DocInput) -> bool {
        if let Some(t) = self.tenant_id {
            if doc.tenant_id != t {
                return false;
            }
        }
        if let Some(ref ts) = self.tenant_ids {
            if !ts.contains(&doc.tenant_id) {
                return false;
            }
        }
        if let Some(ref s) = self.status {
            if doc.status != *s {
                return false;
            }
        }
        if let Some(ref ss) = self.statuses {
            if !ss.iter().any(|x| x == &doc.status) {
                return false;
            }
        }
        if let Some(ref ex) = self.exclude_statuses {
            if ex.iter().any(|x| x == &doc.status) {
                return false;
            }
        }
        if let Some(ref c) = self.category {
            if doc.category != *c {
                return false;
            }
        }
        if let Some(ref cs) = self.categories {
            if !cs.iter().any(|x| x == &doc.category) {
                return false;
            }
        }
        if let Some(ref ex) = self.exclude_categories {
            if ex.iter().any(|x| x == &doc.category) {
                return false;
            }
        }
        if let Some(ym) = self.year_min {
            if doc.year < ym {
                return false;
            }
        }
        if let Some(yx) = self.year_max {
            if doc.year > yx {
                return false;
            }
        }
        true
    }
}

#[inline(never)]
fn matches_id_filter(idf: &IdFilter, id: u64) -> bool {
    if let Some(ref ids) = idf.ids {
        if !ids.contains(&id) {
            return false;
        }
    }
    if let Some(ref ex) = idf.exclude_ids {
        if ex.contains(&id) {
            return false;
        }
    }
    true
}

#[inline(never)]
fn id_filter_len_in_any(groups: &[Vec<FilterSpec>]) -> usize {
    groups
        .iter()
        .flat_map(|g| g.iter())
        .fold(0usize, |acc, b| acc.saturating_add(b.id_filter_len()))
}

#[inline(never)]
fn any_ids_are_sorted(groups: &[Vec<FilterSpec>]) -> bool {
    groups.iter().flat_map(|g| g.iter()).all(FilterSpec::ids_are_sorted)
}

#[inline(never)]
fn any_has_customer_filter(groups: &[Vec<FilterSpec>]) -> bool {
    groups
        .iter()
        .any(|group| !group.is_empty() && group.iter().all(FilterSpec::has_customer_filter))
}

#[inline(never)]
fn one_customer_in_any(groups: &[Vec<FilterSpec>]) -> Option<u32> {
    groups.iter().find_map(|group| {
        let (first, rest) = group.split_first()?;
        let customer = first.one_customer()?;
        rest.iter().all(|branch| branch.one_customer() == Some(customer)).then_some(customer)
    })
}

#[inline(never)]
fn any_needs_roaring(groups: &[Vec<FilterSpec>]) -> bool {
    groups.iter().any(|g| g.iter().any(FilterSpec::needs_roaring))
}

#[inline(never)]
fn steps_in_any(groups: &[Vec<FilterSpec>]) -> u32 {
    groups.iter().flat_map(|g| g.iter()).map(FilterSpec::steps).sum()
}

#[inline(never)]
fn any_has_own_matching(groups: &[Vec<FilterSpec>], pred: &impl Fn(&OwnFilter) -> bool) -> bool {
    groups.iter().any(|g| g.iter().any(|b| b.has_own_matching(pred)))
}

#[inline(never)]
fn matches_any_groups(groups: &[Vec<FilterSpec>], doc: &DocInput) -> bool {
    groups.iter().all(|group| group.iter().any(|branch| branch.matches_doc(doc)))
}

/// How adjacent words in a text search (`q`) combine when no `AND`/`OR` operator is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultOperator {
    /// Any word matches; documents with more words and closer words rank higher.
    #[default]
    Or,
    /// Every word must match (including tokens split on punctuation such as `foo-bar`).
    And,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QueryKind {
    Terms {
        terms: Vec<String>,
        require_all: bool,
        field_mask: FieldMask,
        highlight: bool,
    },
    Phrase {
        terms: Vec<String>,
        slop: u32,
        /// Per-term flag (for index `i > 0`) indicating that `terms[i]` continues the same
        /// contiguous CJK run as `terms[i - 1]` (an overlapping bigram). Empty when no term
        /// continues a CJK run (word-separated and structured JSON phrases).
        #[serde(skip_serializing_if = "Vec::is_empty")]
        cjk_cont: Vec<bool>,
        /// The first word may be the end of a longer one, as in `"*foo bar"`.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        open_start: bool,
        /// The last word may be the start of a longer one, as in `"foo bar*"`.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        open_end: bool,
        field_mask: FieldMask,
        highlight: bool,
    },
    Prefix {
        prefix: String,
        field_mask: FieldMask,
        highlight: bool,
        /// Matches the word itself (and its synonyms) at full weight, and longer words starting
        /// with it below them when the word itself exists in the index.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        prefer_exact: bool,
    },
    Infix {
        needle: String,
        field_mask: FieldMask,
        highlight: bool,
    },
    InfixTerms {
        needles: Vec<String>,
        require_all: bool,
        field_mask: FieldMask,
        highlight: bool,
    },
    Fuzzy {
        term: String,
        max_dist: u8,
        field_mask: FieldMask,
        highlight: bool,
    },
    /// Searches of any kind together, also of this one. The strings of a part are read as in a
    /// search of its own.
    Combined {
        /// Each must match.
        all: Vec<Self>,
        /// If there are any, one or more must match.
        any: Vec<Self>,
        /// None may match.
        none: Vec<Self>,
        /// These raise a document that matches, and change nothing else.
        prefer: Vec<Self>,
        highlight: bool,
    },
    MatchAll,
}

/// Every field that a [`QueryKind`] can have. Serde would read one of an enum with a tag into a copy first, and
/// has all of its code twice for that.
#[derive(Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
struct AnyQuery {
    kind: String,
    #[serde(default, deserialize_with = "not_null")]
    terms: Option<Vec<String>>,
    #[serde(default, deserialize_with = "not_null")]
    prefix: Option<String>,
    #[serde(default, deserialize_with = "not_null")]
    needle: Option<String>,
    #[serde(default, deserialize_with = "not_null")]
    needles: Option<Vec<String>>,
    #[serde(default, deserialize_with = "not_null")]
    term: Option<String>,
    #[serde(default, deserialize_with = "not_null")]
    require_all: Option<bool>,
    #[serde(default, deserialize_with = "not_null")]
    slop: Option<u32>,
    #[serde(default, deserialize_with = "not_null")]
    cjk_cont: Option<Vec<bool>>,
    #[serde(default, deserialize_with = "not_null")]
    open_start: Option<bool>,
    #[serde(default, deserialize_with = "not_null")]
    open_end: Option<bool>,
    #[serde(default, deserialize_with = "not_null")]
    prefer_exact: Option<bool>,
    #[serde(default, deserialize_with = "not_null")]
    max_dist: Option<u8>,
    #[serde(default, deserialize_with = "not_null")]
    all: Option<Vec<QueryKind>>,
    #[serde(default, deserialize_with = "not_null")]
    any: Option<Vec<QueryKind>>,
    #[serde(default, deserialize_with = "not_null")]
    none: Option<Vec<QueryKind>>,
    #[serde(default, deserialize_with = "not_null")]
    prefer: Option<Vec<QueryKind>>,
    #[serde(default, deserialize_with = "not_null")]
    field_mask: Option<FieldMask>,
    #[serde(default, deserialize_with = "not_null")]
    highlight: Option<bool>,
}

/// Says that a field is null, where `Option` would take it as one that is not there.
pub(crate) fn not_null<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

impl<'de> Deserialize<'de> for QueryKind {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // Without the trait it would be the inner one, which takes a list too.
        <AnyQuery as Deserialize>::deserialize(d)?.into_kind()
    }
}

crate::json::only_from_an_object!(AnyQuery, "a search as an object");

impl AnyQuery {
    fn into_kind<E: serde::de::Error>(mut self) -> Result<QueryKind, E> {
        /// Takes what the kind has, so that whatever is left is wrong.
        macro_rules! take {
            (needs $field:ident) => {
                self.$field.take().ok_or_else(|| E::missing_field(stringify!($field)))?
            };
            ($field:ident) => {
                self.$field.take().unwrap_or_default()
            };
        }
        let (kind, fields): (_, &'static [&'static str]) = match self.kind.as_str() {
            "terms" => (
                QueryKind::Terms {
                    terms: take!(needs terms),
                    require_all: take!(require_all),
                    field_mask: take!(field_mask),
                    highlight: take!(highlight),
                },
                &["terms", "require_all", "field_mask", "highlight"],
            ),
            "phrase" => (
                QueryKind::Phrase {
                    terms: take!(needs terms),
                    slop: take!(slop),
                    cjk_cont: take!(cjk_cont),
                    open_start: take!(open_start),
                    open_end: take!(open_end),
                    field_mask: take!(field_mask),
                    highlight: take!(highlight),
                },
                &["terms", "slop", "cjk_cont", "open_start", "open_end", "field_mask", "highlight"],
            ),
            "prefix" => (
                QueryKind::Prefix {
                    prefix: take!(needs prefix),
                    field_mask: take!(field_mask),
                    highlight: take!(highlight),
                    prefer_exact: take!(prefer_exact),
                },
                &["prefix", "field_mask", "highlight", "prefer_exact"],
            ),
            "infix" => (
                QueryKind::Infix {
                    needle: take!(needs needle),
                    field_mask: take!(field_mask),
                    highlight: take!(highlight),
                },
                &["needle", "field_mask", "highlight"],
            ),
            "infix_terms" => (
                QueryKind::InfixTerms {
                    needles: take!(needs needles),
                    require_all: take!(require_all),
                    field_mask: take!(field_mask),
                    highlight: take!(highlight),
                },
                &["needles", "require_all", "field_mask", "highlight"],
            ),
            "fuzzy" => (
                QueryKind::Fuzzy {
                    term: take!(needs term),
                    max_dist: self.max_dist.take().unwrap_or_else(default_max_dist),
                    field_mask: take!(field_mask),
                    highlight: take!(highlight),
                },
                &["term", "max_dist", "field_mask", "highlight"],
            ),
            "combined" => (
                QueryKind::Combined {
                    all: take!(all),
                    any: take!(any),
                    none: take!(none),
                    prefer: take!(prefer),
                    highlight: take!(highlight),
                },
                &["all", "any", "none", "prefer", "highlight"],
            ),
            "match_all" => (QueryKind::MatchAll, &[]),
            other => {
                return Err(E::unknown_variant(
                    other,
                    &[
                        "terms",
                        "phrase",
                        "prefix",
                        "infix",
                        "infix_terms",
                        "fuzzy",
                        "combined",
                        "match_all",
                    ],
                ))
            }
        };
        let left = [
            ("terms", self.terms.is_some()),
            ("prefix", self.prefix.is_some()),
            ("needle", self.needle.is_some()),
            ("needles", self.needles.is_some()),
            ("term", self.term.is_some()),
            ("require_all", self.require_all.is_some()),
            ("slop", self.slop.is_some()),
            ("cjk_cont", self.cjk_cont.is_some()),
            ("open_start", self.open_start.is_some()),
            ("open_end", self.open_end.is_some()),
            ("prefer_exact", self.prefer_exact.is_some()),
            ("max_dist", self.max_dist.is_some()),
            ("all", self.all.is_some()),
            ("any", self.any.is_some()),
            ("none", self.none.is_some()),
            ("prefer", self.prefer.is_some()),
            ("field_mask", self.field_mask.is_some()),
            ("highlight", self.highlight.is_some()),
        ];
        match left.iter().find(|(_, given)| *given) {
            Some((name, _)) => Err(E::unknown_field(name, fields)),
            None => Ok(kind),
        }
    }
}

impl QueryKind {
    /// The fields it looks in. The parts of a combined search each say their own.
    pub const fn field_mask(&self) -> FieldMask {
        match self {
            Self::Terms { field_mask, .. }
            | Self::Phrase { field_mask, .. }
            | Self::Prefix { field_mask, .. }
            | Self::Infix { field_mask, .. }
            | Self::InfixTerms { field_mask, .. }
            | Self::Fuzzy { field_mask, .. } => *field_mask,
            Self::Combined { .. } | Self::MatchAll => FieldMask::All,
        }
    }

    /// Whether it asks for a snippet of the body.
    pub const fn highlights(&self) -> bool {
        match self {
            Self::Terms { highlight, .. }
            | Self::Phrase { highlight, .. }
            | Self::Prefix { highlight, .. }
            | Self::Infix { highlight, .. }
            | Self::InfixTerms { highlight, .. }
            | Self::Fuzzy { highlight, .. }
            | Self::Combined { highlight, .. } => *highlight,
            Self::MatchAll => false,
        }
    }

    /// How many words and patterns it has.
    pub fn word_count(&self) -> usize {
        match self {
            Self::Terms { terms, .. } | Self::Phrase { terms, .. } => terms.len(),
            Self::InfixTerms { needles, .. } => needles.len(),
            Self::Prefix { .. } | Self::Infix { .. } | Self::Fuzzy { .. } => 1,
            Self::MatchAll => 0,
            Self::Combined { all, any, none, prefer, .. } => {
                let parts = all.iter().chain(any).chain(none).chain(prefer);
                parts.map(Self::word_count).sum()
            }
        }
    }

    /// Asks for a snippet of the body.
    pub fn set_highlight(&mut self, on: bool) {
        match self {
            Self::Terms { highlight, .. }
            | Self::Phrase { highlight, .. }
            | Self::Prefix { highlight, .. }
            | Self::Infix { highlight, .. }
            | Self::InfixTerms { highlight, .. }
            | Self::Fuzzy { highlight, .. }
            | Self::Combined { highlight, .. } => *highlight = on,
            Self::MatchAll => {}
        }
    }
}

const fn default_max_dist() -> u8 {
    1
}

/// Which field `group_by` collapses matching hits on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GroupField {
    /// An own field (`filter`, `number` or `date`).
    Own(String, crate::own::FieldKind),
    /// The `customer` field (`tenant_id`).
    Customer(String),
}

impl GroupField {
    pub fn name(&self) -> &str {
        match self {
            Self::Own(name, _) | Self::Customer(name) => name,
        }
    }
}

/// Collapses matching hits by a field, keeping up to `limit` hits per distinct group.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GroupBy {
    pub field: GroupField,
    /// Hits kept per group (1..=`MAX_GROUP_LIMIT`).
    pub limit: usize,
}

#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: QueryKind,
    pub filter: FilterSpec,
    pub exclude_terms: Vec<String>,
    pub field_weights: Option<FieldWeights>,
    pub sort_by: SortBy,
    pub limit: usize,
    pub offset: usize,
    pub need_exact_total: bool,
    pub need_facets: bool,
    /// Own fields whose values are counted. [`DocMapper::read_facets`] makes them.
    pub facets: Few<OwnCount>,
    /// The order of the hits by own fields, instead of `sort_by`. [`DocMapper::read_sort`] makes it.
    pub sort: Few<OwnSort>,
    /// Begins after a hit with these values in `sort`, which has to end with the ID.
    pub after: Few<After>,
    /// Collapses hits by a `filter`, `number`, `date` or `customer` field. [`DocMapper::read_group_by`] makes it.
    pub group_by: Option<Box<GroupBy>>,
    pub enable_proximity_boost: bool,
    pub include_docs: bool,
    pub highlight_pre: Option<String>,
    pub highlight_post: Option<String>,
    /// Escapes `&`, `<`, `>`, `"`, and `'` in document text inside `snippet` and `highlighted_title`
    /// while leaving `highlight_pre`, `highlight_post`, and `"..."` untouched. On unless it is `false`.
    pub highlight_escape_html: bool,
    /// The most characters of text in a snippet, from 24 to 4,096: 180 when left out.
    pub snippet_chars: Option<usize>,
    pub explain: bool,
    /// Adds a [`SearchProfile`] to the response.
    pub profile: bool,
    /// Rare words, and words that no document has, also find words that are spelled much like them, ranked lower.
    /// See [`SimilarWords`].
    pub allow_typos: bool,
    /// Whether documents that have a word just as it was typed come before those with another form of it. As
    /// the setting of the index says when left out, and only an index with the setting takes `true`.
    pub typed_words_first: Option<bool>,
    /// Says how to spell a search with words that no document has. See [`SearchResponse::did_you_mean`].
    pub suggest_spelling: bool,
    /// The search as the caller typed it, for `suggest_spelling`. Without it, the text is made from
    /// `query`.
    pub typed: Option<String>,
    /// With `include_docs`, reads only this hit's document. For programs that embed the engine.
    pub only_doc: Option<u64>,
    /// Gives hits in another order than relevance their scores too, which are 1 otherwise. For programs that
    /// read page by page, with [`first_hits`](crate::TalonEngine::first_hits).
    pub need_scores: bool,
    /// Whether to include `private` text fields in matching, ranking, spelling, and `include_docs`.
    pub include_private: bool,
    /// The most ms that the search can take. Then it is stopped with an error (see
    /// [`crate::is_search_timeout`]). 0 for no limit, and 2,000 when left out.
    pub search_timeout_ms: Option<u64>,
    /// When the whole request has to be answered that this search is a part of, and how large the answer
    /// can be.
    pub deadline: Option<Deadline>,
    /// Why the text that it was read from is too large to be a search. It finds nothing, and
    /// `check_size` gives this error.
    pub refused: Option<String>,
}

/// About how many bytes one stored document's texts take in an answer.
pub(crate) fn doc_text_bytes(d: &DocInput) -> usize {
    let texts = [&d.category, &d.status, &d.title, &d.heading, &d.code, &d.body, &d.key, &d.extra];
    128 + texts.into_iter().map(String::len).sum::<usize>()
}

impl SearchHit {
    /// About how many bytes the texts of this hit take in an answer.
    pub(crate) fn text_bytes(&self) -> usize {
        let len = |text: &Option<String>| text.as_ref().map_or(0, String::len);
        let doc = self.doc.as_ref().map_or(0, doc_text_bytes);
        let explanation = self.explanation.as_ref().map_or(0, |e| {
            let terms = e.terms.iter().map(|t| 100 + t.term.len()).sum::<usize>();
            128 + terms + e.parts.iter().map(|p| 48 + p.part.len()).sum::<usize>()
        });
        let own = [&self.index, &self.key, &self.snippet, &self.highlighted_title].map(len);
        64 + own.iter().sum::<usize>() + doc + explanation
    }
}

/// About how many bytes one field's facet counts take in an answer.
pub(crate) fn field_count_bytes(counts: &FieldCounts) -> usize {
    let text = |value: &Value| 28 + value.as_str().map_or(8, str::len);
    let values = counts.values.iter().flatten().map(|v| text(&v.value)).sum::<usize>();
    values + 64 * (1 + counts.ranges.as_ref().map_or(0, Vec::len))
}

impl SearchResponse {
    /// About how many bytes the built-in facet counts take in an answer.
    pub(crate) fn built_in_facet_bytes(&self) -> usize {
        self.facets.as_ref().map_or(0, |f| {
            let texts = f.statuses.iter().chain(&f.categories).map(|(text, _)| 8 + text.len());
            texts.sum::<usize>() + 16 * (f.tenants.len() + f.years.len())
        })
    }
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query: QueryKind::Terms {
                terms: Vec::new(),
                require_all: false,
                field_mask: FieldMask::All,
                highlight: false,
            },
            filter: FilterSpec::default(),
            exclude_terms: Vec::new(),
            field_weights: None,
            sort_by: SortBy::Relevance,
            limit: default_limit(),
            offset: 0,
            need_exact_total: false,
            need_facets: false,
            facets: Few::NONE,
            sort: Few::NONE,
            after: Few::NONE,
            group_by: None,
            enable_proximity_boost: default_proximity_boost(),
            include_docs: false,
            highlight_pre: None,
            highlight_post: None,
            highlight_escape_html: default_escape_html(),
            snippet_chars: None,
            explain: false,
            profile: false,
            allow_typos: false,
            typed_words_first: None,
            suggest_spelling: false,
            typed: None,
            only_doc: None,
            need_scores: false,
            include_private: false,
            search_timeout_ms: None,
            deadline: None,
            refused: None,
        }
    }
}

impl SearchRequest {
    #[inline]
    pub fn effective_limit(&self) -> usize {
        self.limit.clamp(1, MAX_SEARCH_LIMIT)
    }

    #[inline]
    pub fn effective_offset(&self) -> usize {
        self.offset.min(MAX_SEARCH_OFFSET)
    }

    pub(crate) fn clock(&self) -> Clock {
        Clock::new(self.search_timeout_ms, self.deadline.as_ref())
    }

    /// Refuses a search that asks for so much at once that it could keep a core busy for minutes,
    /// and one whose options contradict each other.
    /// Call it on a request that comes from outside the program, before `search`.
    pub fn check_size(&self) -> Result<(), String> {
        if let Some(why) = &self.refused {
            return Err(why.clone());
        }
        // Asking for the same substring twice asks for nothing more.
        let different = |needles: &[String]| {
            needles.iter().map(|n| lowercase(n)).collect::<KeyedSet<_>>().len()
        };
        let mut size = combined::size_of(&self.query)?;
        let (words, most, what) = match &self.query {
            QueryKind::Phrase { .. } => (size.words, MAX_PHRASE_WORDS, "words in one phrase"),
            QueryKind::InfixTerms { needles, require_all, .. } => {
                let count = different(needles);
                if *require_all {
                    (count, MAX_REQUIRED_SUBSTRINGS, "substrings that must all match")
                } else {
                    (count, MAX_QUERY_WORDS, "substrings")
                }
            }
            QueryKind::Prefix { prefix, .. } if is_cjk_compound(prefix) => {
                if size.phrase_words > 0 {
                    (size.phrase_words, MAX_PHRASE_WORDS, "words in one phrase")
                } else {
                    (size.words, MAX_QUERY_WORDS, "words")
                }
            }
            QueryKind::Infix { needle, .. } if is_cjk_compound(needle) => {
                (size.phrase_words, MAX_PHRASE_WORDS, "words in one phrase")
            }
            QueryKind::Fuzzy { term, .. } if is_cjk_compound(term) => {
                (size.phrase_words, MAX_PHRASE_WORDS, "words in one phrase")
            }
            QueryKind::Terms { .. }
            | QueryKind::MatchAll
            | QueryKind::Prefix { .. }
            | QueryKind::Infix { .. }
            | QueryKind::Fuzzy { .. }
            | QueryKind::Combined { .. } => (size.words, MAX_QUERY_WORDS, "words"),
        };
        if words > most {
            return Err(format!("invalid search: it has {words} {what}; the most is {most}"));
        }
        let mut excluded_words = 0usize;
        let mut compound_excludes = 0usize;
        for term in &self.exclude_terms {
            if is_cjk_compound(term) {
                let len = cjk_expanded_len(term);
                size.phrase_words += len;
                size.parts += 1;
                excluded_words += len;
                compound_excludes += 1;
            } else {
                excluded_words += 1;
            }
        }
        let has_compound_infix = matches!(
            &self.query,
            QueryKind::InfixTerms { needles, .. } if needles.iter().any(|n| is_cjk_compound(n))
        );
        let check_parts = matches!(self.query, QueryKind::Combined { .. })
            || compound_excludes > 0
            || has_compound_infix;
        if check_parts && size.parts > combined::MAX_PARTS {
            return Err(format!(
                "invalid search: it has {} parts; the most is {}. A phrase, a pattern or a list of words is one part, and an end of a phrase cut with `*` to three letters or fewer is several",
                size.parts,
                combined::MAX_PARTS
            ));
        }
        if size.phrase_words > MAX_PHRASE_WORDS {
            return Err(format!(
                "invalid search: it has {} words in phrases; the most is {MAX_PHRASE_WORDS}",
                size.phrase_words
            ));
        }
        for tag in [&self.highlight_pre, &self.highlight_post].into_iter().flatten() {
            if tag.len() > MAX_HIGHLIGHT_TAG_BYTES {
                return Err(format!(
                    "invalid search: a highlight tag has {} bytes; the most is {MAX_HIGHLIGHT_TAG_BYTES}",
                    tag.len()
                ));
            }
        }
        let all = words + excluded_words;
        if all > MAX_QUERY_WORDS {
            return Err(format!(
                "invalid search: it has {all} words with the excluded ones; the most is {MAX_QUERY_WORDS}"
            ));
        }
        if let Some(group_by) = self.group_by.as_deref() {
            check_group_by_size(group_by, !self.after.is_empty())?;
        }
        Ok(())
    }
}

#[cold]
#[inline(never)]
fn check_group_by_size(group_by: &GroupBy, has_after: bool) -> Result<(), String> {
    if group_by.limit == 0 || group_by.limit > MAX_GROUP_LIMIT {
        return Err(format!(
            "invalid `group_by.limit`: {}; must be from 1 to {MAX_GROUP_LIMIT}",
            group_by.limit
        ));
    }
    if has_after {
        return Err(
            "`group_by` cannot be combined with `after`; use `offset` to paginate grouped results"
                .to_owned(),
        );
    }
    Ok(())
}

/// Asks for the last word of `q` to be completed. See [`crate::EngineCore::complete`].
#[derive(Debug, Clone)]
pub struct CompleteRequest {
    /// What has been typed so far.
    pub q: String,
    pub filter: FilterSpec,
    pub limit: usize,
    /// Whether to complete words from `private` text fields as well.
    pub include_private: bool,
    /// As for a search.
    pub search_timeout_ms: Option<u64>,
    pub deadline: Option<Deadline>,
}

const fn default_completions() -> usize {
    5
}

impl CompleteRequest {
    pub fn new(q: &str) -> Self {
        Self {
            q: q.to_owned(),
            filter: FilterSpec::default(),
            limit: default_completions(),
            include_private: false,
            search_timeout_ms: None,
            deadline: None,
        }
    }

    pub(crate) fn clock(&self) -> Clock {
        Clock::new(self.search_timeout_ms, self.deadline.as_ref())
    }
}

/// Whole searches, the best first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Completions {
    pub completions: Vec<String>,
}

/// A search as text, and its options.
#[derive(Debug, Clone)]
pub struct ParsedSearchRequest {
    pub query: String,
    pub limit: usize,
    pub offset: usize,
    pub filter: FilterSpec,
    pub exclude_terms: Vec<String>,
    pub field_weights: Option<FieldWeights>,
    pub sort_by: SortBy,
    pub need_exact_total: bool,
    pub need_facets: bool,
    /// Own fields whose values are counted. [`DocMapper::read_facets`] makes them.
    pub facets: Few<OwnCount>,
    /// The order of the hits by own fields, instead of `sort_by`. [`DocMapper::read_sort`] makes it.
    pub sort: Few<OwnSort>,
    /// Begins after a hit with these values in `sort`, which has to end with the ID.
    pub after: Few<After>,
    /// Collapses hits by a `filter`, `number`, `date` or `customer` field. [`DocMapper::read_group_by`] makes it.
    pub group_by: Option<Box<GroupBy>>,
    pub enable_proximity_boost: bool,
    pub highlight: bool,
    pub include_docs: bool,
    pub highlight_pre: Option<String>,
    pub highlight_post: Option<String>,
    /// Escapes `&`, `<`, `>`, `"`, and `'` in document text inside `snippet` and `highlighted_title`
    /// while leaving `highlight_pre`, `highlight_post`, and `"..."` untouched. On unless it is `false`.
    pub highlight_escape_html: bool,
    /// The most characters of text in a snippet, from 24 to 4,096: 180 when left out.
    pub snippet_chars: Option<usize>,
    pub explain: bool,
    /// Adds a [`SearchProfile`] to the response.
    pub profile: bool,
    /// Rare words, and words that no document has, also find words that are spelled much like them, ranked lower.
    /// See [`SimilarWords`].
    pub allow_typos: bool,
    /// Whether documents that have a word just as it was typed come before those with another form of it. As
    /// the setting of the index says when left out, and only an index with the setting takes `true`.
    pub typed_words_first: Option<bool>,
    /// Says how to spell a search with words that no document has. See [`SearchResponse::did_you_mean`].
    pub suggest_spelling: bool,
    /// Refuses a `query` with a sign that has no effect, such as `@titel mug` or an open quote.
    pub strict_syntax: bool,
    /// How adjacent words in `query` combine when no `AND`/`OR` operator is written (`Or` by default).
    pub default_operator: DefaultOperator,
    /// Turns a trailing plain word of `query` (at least 2 letters, with no trailing space) into a
    /// prefix search that still ranks exact/stemmed matches ahead of prefix-only matches.
    pub prefix_last_term: bool,
    /// Whether to include `private` text fields in matching, ranking, spelling, and `include_docs`.
    pub include_private: bool,
    /// As in [`SearchRequest`].
    pub search_timeout_ms: Option<u64>,
}

impl Default for ParsedSearchRequest {
    fn default() -> Self {
        Self {
            query: String::new(),
            limit: default_limit(),
            offset: 0,
            filter: FilterSpec::default(),
            exclude_terms: Vec::new(),
            field_weights: None,
            sort_by: SortBy::Relevance,
            need_exact_total: false,
            need_facets: false,
            facets: Few::NONE,
            sort: Few::NONE,
            after: Few::NONE,
            group_by: None,
            enable_proximity_boost: default_proximity_boost(),
            highlight: false,
            include_docs: false,
            highlight_pre: None,
            highlight_post: None,
            highlight_escape_html: default_escape_html(),
            snippet_chars: None,
            explain: false,
            profile: false,
            allow_typos: false,
            typed_words_first: None,
            suggest_spelling: false,
            strict_syntax: false,
            default_operator: DefaultOperator::Or,
            prefix_last_term: false,
            include_private: false,
            search_timeout_ms: None,
        }
    }
}

impl ParsedSearchRequest {
    /// Reads `query`, which can have the caller's names of fields, as `mapper` says. An error says
    /// why the search is refused.
    pub fn into_search_request(self, mapper: &DocMapper) -> Result<SearchRequest, String> {
        let read = text_query::read_with(
            &self.query,
            mapper,
            self.default_operator == DefaultOperator::And,
            self.prefix_last_term,
        );
        if let Some(note) = read.note.as_ref().filter(|_| self.strict_syntax) {
            return Err(note.error(&self.query));
        }
        let mut req = request_of(read, self.limit);
        req.offset = self.offset.min(MAX_SEARCH_OFFSET);
        req.filter = self.filter;
        if !self.exclude_terms.is_empty() {
            let mut seen: KeyedSet<String> = req.exclude_terms.iter().cloned().collect();
            for t in self.exclude_terms {
                let low = lowercase(t.trim());
                if !low.is_empty() && seen.insert(low.clone()) {
                    req.exclude_terms.push(low);
                }
            }
        }
        req.field_weights = self.field_weights;
        req.sort_by = self.sort_by;
        req.need_exact_total = self.need_exact_total;
        req.need_facets = self.need_facets;
        req.facets = self.facets;
        req.sort = self.sort;
        req.after = self.after;
        req.group_by = self.group_by;
        req.enable_proximity_boost = self.enable_proximity_boost;
        req.include_docs = self.include_docs;
        req.highlight_pre = self.highlight_pre;
        req.highlight_post = self.highlight_post;
        req.highlight_escape_html = self.highlight_escape_html;
        req.snippet_chars = self.snippet_chars;
        req.explain = self.explain;
        req.profile = self.profile;
        req.allow_typos = self.allow_typos;
        req.typed_words_first = self.typed_words_first;
        req.suggest_spelling = self.suggest_spelling;
        req.include_private = self.include_private;
        req.search_timeout_ms = self.search_timeout_ms;
        req.typed = self.suggest_spelling.then_some(self.query);
        if self.highlight {
            req.query.set_highlight(true);
        }
        req.check_size()?;
        Ok(req)
    }
}

pub(crate) const fn default_limit() -> usize {
    20
}
pub(crate) const fn default_proximity_boost() -> bool {
    true
}

/// A page puts the marks into its HTML, and the text of a document comes along.
pub(crate) const fn default_escape_html() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TermExplain {
    pub term: String,
    pub idf: f32,
    pub tf_title: u32,
    #[serde(default)]
    pub tf_heading: u32,
    pub tf_code: u32,
    #[serde(rename = "tf_text")]
    pub tf_body: u32,
    pub score: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreExplain {
    pub total_score: f32,
    pub base_score: f32,
    pub proximity_or_phrase_boost: f32,
    pub matched_fields: Vec<String>,
    pub terms: Vec<TermExplain>,
    /// For a combined search: what each part added. Together they are `total_score`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<PartExplain>,
}

/// One part of a combined search, as it is typed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartExplain {
    pub part: String,
    /// Whether the document has it. It adds nothing to the score when the group around it does not match.
    pub matched: bool,
    pub score: f32,
}

/// Per-hit group metadata when `group_by` is set (stored parallel to [`SearchResponse::hits`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HitGroup {
    /// Additional matching hits in the same group when `group_by.limit > 1`, ordered by rank.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_hits: Vec<SearchHit>,
    /// Total number of matching documents in this group.
    pub group_total: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    /// The name of its index, when several were searched. IDs can be the same in two of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    pub id: u64,
    /// The caller's ID when it is a text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub score: f32,
    /// The part of the body with the best matches, marked. See [`ParsedSearchRequest::highlight`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    /// The whole title, with its matches marked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlighted_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<DocInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explanation: Option<ScoreExplain>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FacetCounts {
    pub tenants: Vec<(u32, u64)>,
    pub statuses: Vec<(String, u64)>,
    pub categories: Vec<(String, u64)>,
    pub years: Vec<(u32, u64)>,
}

/// Freeing millions of texts takes longer than a search may go on after its time, so another thread does it.
impl Drop for FacetCounts {
    fn drop(&mut self) {
        const MANY: usize = 1 << 20;
        for texts in [&mut self.statuses, &mut self.categories] {
            if texts.len() >= MANY {
                let texts = std::mem::take(texts);
                // Without a new thread, this one does it.
                let _ = std::thread::Builder::new().spawn(move || drop(texts));
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SearchResponse {
    pub hits: Vec<SearchHit>,
    pub total_hits: u64,
    pub facets: Option<FacetCounts>,
    /// The counts that the request asked for in `facets`, by field.
    pub counts: Option<BTreeMap<String, FieldCounts>>,
    /// What `after` takes for the page after this one: the values that `sort` took of the last hit, and in a
    /// search of several indexes the number of its index. Numbers beyond 2^53 are texts, as JavaScript would
    /// round them. There is none after a page that is not full, or when `sort` does not end with the ID.
    /// The page after a full one can be empty.
    pub next: Option<Vec<Value>>,
    /// Present when the request set `profile`.
    pub profile: Option<Box<SearchProfile>>,
    /// With `allow_typos`: the words that also found others, each with those.
    pub similar_words: Vec<SimilarWords>,
    /// With `suggest_spelling`: the whole search with its misspelled words replaced, to be searched
    /// for with the same filter.
    pub did_you_mean: Option<String>,
    /// With `explain`, when the search found nothing: why.
    pub no_hits: Option<Box<NoHits>>,
    /// Whether the search opted into `private` fields (controls `hit.doc` serialization).
    pub include_private: bool,
    /// Present only when `group_by` is set: parallel to `hits`, holding each group's extra hits
    /// and total match count. Serialized inline on each hit object in JSON so `SearchHit` pays
    /// zero size or drop-glue overhead on non-grouped searches.
    pub groups: Option<Box<Vec<HitGroup>>>,
}

impl Serialize for SearchResponse {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq, SerializeStruct};

        struct GroupedHit<'a>(&'a SearchHit, Option<&'a HitGroup>);
        impl Serialize for GroupedHit<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let hit = self.0;
                let mut map = serializer.serialize_map(None)?;
                if let Some(index) = &hit.index {
                    map.serialize_entry("index", index)?;
                }
                map.serialize_entry("id", &hit.id)?;
                if let Some(key) = &hit.key {
                    map.serialize_entry("key", key)?;
                }
                map.serialize_entry("score", &hit.score)?;
                if let Some(snippet) = &hit.snippet {
                    map.serialize_entry("snippet", snippet)?;
                }
                if let Some(highlighted_title) = &hit.highlighted_title {
                    map.serialize_entry("highlighted_title", highlighted_title)?;
                }
                if let Some(doc) = &hit.doc {
                    map.serialize_entry("doc", doc)?;
                }
                if let Some(explanation) = &hit.explanation {
                    map.serialize_entry("explanation", explanation)?;
                }
                if let Some(group) = self.1 {
                    if !group.group_hits.is_empty() {
                        map.serialize_entry("group_hits", &group.group_hits)?;
                    }
                    map.serialize_entry("group_total", &group.group_total)?;
                }
                map.end()
            }
        }

        struct SerializeHits<'a>(&'a [SearchHit], Option<&'a [HitGroup]>);
        impl Serialize for SerializeHits<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
                match self.1 {
                    None => {
                        for hit in self.0 {
                            seq.serialize_element(hit)?;
                        }
                    }
                    Some(groups) => {
                        for (i, hit) in self.0.iter().enumerate() {
                            seq.serialize_element(&GroupedHit(hit, groups.get(i)))?;
                        }
                    }
                }
                seq.end()
            }
        }

        let mut st = serializer.serialize_struct("SearchResponse", 8)?;
        st.serialize_field(
            "hits",
            &SerializeHits(&self.hits, self.groups.as_deref().map(Vec::as_slice)),
        )?;
        st.serialize_field("total_hits", &self.total_hits)?;
        if let Some(counts) = &self.counts {
            st.serialize_field("facets", counts)?;
        }
        if let Some(next) = &self.next {
            st.serialize_field("next", next)?;
        }
        if let Some(profile) = &self.profile {
            st.serialize_field("profile", profile)?;
        }
        if !self.similar_words.is_empty() {
            st.serialize_field("similar_words", &self.similar_words)?;
        }
        if let Some(did_you_mean) = &self.did_you_mean {
            st.serialize_field("did_you_mean", did_you_mean)?;
        }
        if let Some(no_hits) = &self.no_hits {
            st.serialize_field("no_hits", no_hits)?;
        }
        st.end()
    }
}

impl<'de> Deserialize<'de> for SearchResponse {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct WireHit {
            #[serde(default)]
            index: Option<String>,
            id: u64,
            #[serde(default)]
            key: Option<String>,
            score: f32,
            #[serde(default)]
            snippet: Option<String>,
            #[serde(default)]
            highlighted_title: Option<String>,
            #[serde(default)]
            doc: Option<DocInput>,
            #[serde(default)]
            explanation: Option<ScoreExplain>,
            #[serde(default)]
            group_hits: Vec<SearchHit>,
            #[serde(default)]
            group_total: Option<u64>,
        }

        #[derive(Deserialize)]
        struct WireResponse {
            hits: Vec<WireHit>,
            total_hits: u64,
            #[serde(default, rename = "facets")]
            counts: Option<BTreeMap<String, FieldCounts>>,
            #[serde(default)]
            next: Option<Vec<Value>>,
            #[serde(default)]
            profile: Option<Box<SearchProfile>>,
            #[serde(default)]
            similar_words: Vec<SimilarWords>,
            #[serde(default)]
            did_you_mean: Option<String>,
            #[serde(default)]
            no_hits: Option<Box<NoHits>>,
        }

        let wire = WireResponse::deserialize(deserializer)?;
        let has_groups =
            wire.hits.iter().any(|h| h.group_total.is_some() || !h.group_hits.is_empty());
        let mut hits = Vec::with_capacity(wire.hits.len());
        let mut groups = has_groups.then(|| Vec::with_capacity(wire.hits.len()));
        for h in wire.hits {
            hits.push(SearchHit {
                index: h.index,
                id: h.id,
                key: h.key,
                score: h.score,
                snippet: h.snippet,
                highlighted_title: h.highlighted_title,
                doc: h.doc,
                explanation: h.explanation,
            });
            if let Some(g) = &mut groups {
                let total = h.group_total.unwrap_or_else(|| 1 + h.group_hits.len() as u64);
                g.push(HitGroup { group_hits: h.group_hits, group_total: total });
            }
        }
        Ok(Self {
            hits,
            total_hits: wire.total_hits,
            facets: None,
            counts: wire.counts,
            next: wire.next,
            profile: wire.profile,
            similar_words: wire.similar_words,
            did_you_mean: wire.did_you_mean,
            no_hits: wire.no_hits,
            include_private: false,
            groups: groups.map(Box::new),
        })
    }
}

/// Why a search found nothing. All counts are of documents that its filter allows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoHits {
    /// The likely reason, in a sentence.
    pub reason: String,
    /// How many documents the filter allows.
    pub documents: u64,
    /// The first 16 words or patterns of the search, and how many documents have each.
    pub words: Vec<WordCount>,
    /// How many documents the search finds without its excluded words, when it has any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub without_excluded: Option<u64>,
    /// The fields that were searched.
    pub fields: Vec<String>,
    /// Fields that a search does not look in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_searched: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WordCount {
    pub word: String,
    pub documents: u64,
}

/// A word of the search and those near it that the search also looked for, the nearest first. Two words that
/// documents have as one, or one that they have as two, are one text with a space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimilarWords {
    pub word: String,
    pub similar: Vec<String>,
}

/// Where one search spent its time. The four stages add up to `total_ms`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchProfile {
    pub total_ms: f64,
    /// Looking up the words and those near them, and finding those that a prefix, substring or typo stands for. With
    /// one segment and nothing in memory, the segment's own time includes this. Over several indexes,
    /// also counting the words in all of them.
    pub prepare_ms: f64,
    pub segments_ms: f64,
    /// Searching the documents that are still in memory. 0 over several indexes, where `segments_ms`
    /// includes it.
    pub memory_ms: f64,
    /// Ordering the matches and fetching documents and snippets for the page.
    pub finish_ms: f64,
    /// The segments were shared out between threads, so their times can add up to more than
    /// `segments_ms`.
    pub parallel: bool,
    /// Documents in memory.
    pub memory_docs: usize,
    pub segments: Vec<SegmentProfile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentProfile {
    /// Documents in the segment, deleted ones included.
    pub docs: u32,
    pub ms: f64,
    /// Matches counted. Without `need_exact_total` a search may stop before it has seen them all.
    pub matched: u64,
    /// Blocks of up to 128 documents that were read from the words' lists.
    pub doc_blocks: u64,
    /// Blocks of word positions that were read, for phrases, closeness and single fields.
    pub position_blocks: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The plain-filter discriminant must stay exact: `false` only when no ID filter can
    /// be present, and set by every mutator that can add one.
    #[test]
    fn a_structured_search_is_an_object_with_the_fields_of_its_kind() {
        let read = |json: &str| serde_json::from_str::<QueryKind>(json).map_err(|e| e.to_string());
        let red = r#"{"kind":"terms","terms":["red"]}"#;
        let QueryKind::Terms { terms, require_all: false, highlight: false, .. } =
            read(red).unwrap()
        else {
            panic!("{red}");
        };
        assert_eq!(terms, ["red"]);
        read(&format!(r#"{{"kind":"combined","all":[{red}]}}"#)).unwrap();
        for (wrong, why) in [
            (r#"["terms",["red"]]"#, "a search as an object"),
            (r#"{"kind":"combined","all":[["terms",["red"]]]}"#, "a search as an object"),
            (r#"{"kind":"terms"}"#, "missing field `terms`"),
            (r#"{"terms":["red"]}"#, "missing field `kind`"),
            (r#"{"kind":"terms","terms":["red"],"slop":1}"#, "unknown field `slop`"),
            (r#"{"kind":"terms","terms":["red"],"slip":1}"#, "unknown field `slip`"),
            (r#"{"kind":"terms","terms":["red"],"terms":["blue"]}"#, "duplicate field `terms`"),
            (r#"{"kind":"terms","terms":["red"],"highlight":null}"#, "invalid type: null"),
            (r#"{"kind":"word"}"#, "unknown variant `word`"),
        ] {
            let e = read(wrong).unwrap_err();
            assert!(e.contains(why), "{wrong}: {e}");
        }
    }

    #[test]
    fn may_have_ids_discriminant_tracks_id_filter_mutators() {
        let plain = FilterSpec { status: Some("active".into()), ..FilterSpec::default() };
        assert!(!plain.may_have_ids() && !plain.has_ids());

        let mut by_id = FilterSpec::default();
        by_id.id_filter_mut().ids = Some(vec![1]);
        assert!(by_id.may_have_ids() && by_id.has_ids());

        let mut by_group = FilterSpec::default();
        by_group.push_any_group(vec![FilterSpec::default()]);
        assert!(by_group.may_have_ids() && !by_group.has_ids());

        let mut by_extend = FilterSpec::default();
        by_extend.extend_any_groups([vec![FilterSpec::default()]]);
        assert!(by_extend.may_have_ids() && !by_extend.has_ids());

        by_extend.extend_any_groups(std::iter::empty());
        assert!(by_extend.may_have_ids());
        let mut untouched = FilterSpec::default();
        untouched.extend_any_groups(std::iter::empty());
        assert!(!untouched.may_have_ids());
    }

    #[test]
    fn requests_at_the_limits_pass_and_one_more_is_refused() {
        let list = |n: usize| (0..n).map(|i| format!("w{i}")).collect::<Vec<_>>();
        let words = |n, sep: &str| list(n).join(sep);
        let wrapped =
            |n, sep: &str| list(n).iter().map(|w| format!("*{w}*")).collect::<Vec<_>>().join(sep);
        let check = |query: String, exclude: usize| {
            let r = ParsedSearchRequest {
                query,
                exclude_terms: list(exclude),
                ..ParsedSearchRequest::default()
            };
            r.into_search_request(&DocMapper::new(&crate::IndexSchema::default()))
        };
        for (query, exclude, ok) in [
            (words(1024, " "), 0, true),
            (words(1025, " "), 0, false),
            (words(1000, " "), 24, true),
            (words(1000, " "), 25, false),
            (format!("\"{}\"", words(256, " ")), 0, true),
            (format!("\"{}\"", words(257, " ")), 0, false),
            (wrapped(64, " "), 0, true),
            (wrapped(65, " "), 0, false),
            (wrapped(1024, "|"), 0, true),
            (wrapped(1025, "|"), 0, false),
            ("*".to_owned(), 1024, true),
            ("*".to_owned(), 1025, false),
        ] {
            let start: String = query.chars().take(12).collect();
            assert_eq!(check(query, exclude).is_ok(), ok, "{start} with {exclude} excluded");
        }
        // Signs alone take memory too: 4 million `|` would take hundreds of MB.
        let last = format!("mug{}", " ".repeat(256 * 1024 - 3));
        assert!(check(last.clone(), 0).is_ok());
        for (text, why) in [
            (last + " ", "invalid search: its text has 262145 bytes; the most is 262144"),
            (
                "|".repeat(4_000_000),
                "invalid search: its text has 4000000 bytes; the most is 262144",
            ),
            ("| mug ".repeat(5000), "invalid search: its text has more than 8192 words and signs"),
            (
                "a* ) ) )".repeat(5000),
                "invalid search: its text has more than 8192 words and signs",
            ),
        ] {
            for strict_syntax in [false, true] {
                let query = text.clone();
                let typed =
                    ParsedSearchRequest { query, strict_syntax, ..ParsedSearchRequest::default() };
                let mapper = DocMapper::new(&crate::IndexSchema::default());
                assert_eq!(typed.into_search_request(&mapper).unwrap_err(), why);
            }
            assert_eq!(crate::parser::parse_query(&text, 5).check_size().unwrap_err(), why);
        }
        // Asking for the same thing again is not asking for more.
        assert!(check(["*ab* *cd*"; 100].join(" "), 0).is_ok());
        for (copies, require_all, exclude) in [(600, true, 0), (32, true, 961), (250, false, 600)] {
            let repeated = SearchRequest {
                query: QueryKind::InfixTerms {
                    needles: ["Health", "health"]
                        .repeat(copies)
                        .into_iter()
                        .map(Into::into)
                        .collect(),
                    require_all,
                    field_mask: FieldMask::All,
                    highlight: false,
                },
                exclude_terms: list(exclude),
                ..Default::default()
            };
            assert_eq!(repeated.check_size(), Ok(()), "{copies} copies, {exclude} excluded");
        }
        let tag = |n| SearchRequest { highlight_pre: Some("x".repeat(n)), ..Default::default() };
        assert!(tag(1024).check_size().is_ok());
        assert!(tag(1025).check_size().is_err());
    }
}

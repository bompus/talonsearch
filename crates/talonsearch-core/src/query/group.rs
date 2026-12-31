//! Server-side result collapsing (`group_by`) across L0, segments, and several indexes.
//!
//! Matched hits arrive in final rank order (relevance or `sort`). Each hit's group key is resolved
//! directly from `own` columns, `roaring.tenants`, or L0 tables without reading stored documents.
//! Documents with a missing/`null` value in an own field each form their own singleton group so they
//! are never collapsed together.

use super::cursor::InternalHit;
use super::Part;
use crate::clock::{Clock, Ticks, MOST_GROUP_CANDIDATES};
use crate::doc::{GroupBy, GroupField, HitGroup, SearchHit, MAX_GROUP_LIMIT};
use crate::invalid_input;
use crate::keyed::KeyedMap;
#[cfg(not(target_family = "wasm"))]
use crate::own::file::FirstValueReader;
use crate::own::{FieldKind, OwnFirst};
use crate::schema::IndexSchema;
#[cfg(not(target_family = "wasm"))]
use crate::segment::MmapSegment;
use std::borrow::Cow;
use std::io;

/// One collapsed group kept for the requested page.
pub(super) struct GroupedHit {
    pub(super) index: usize,
    pub(super) lead: InternalHit,
    pub(super) extras: Vec<(usize, InternalHit)>,
    pub(super) group_total: u64,
}

/// Collapsed page of distinct groups and the exact total count of distinct matching groups.
pub(super) struct Collapsed {
    pub(super) hits: Vec<GroupedHit>,
    pub(super) total_groups: u64,
}

/// Validates that `group_by` is compatible with `schema` and `after`.
#[cold]
#[inline(never)]
pub(super) fn check_schema(
    schema: &IndexSchema,
    group_by: &GroupBy,
    has_after: bool,
) -> io::Result<()> {
    if group_by.limit == 0 || group_by.limit > MAX_GROUP_LIMIT {
        return Err(invalid_input(format!(
            "invalid `group_by.limit`: {}; must be from 1 to {MAX_GROUP_LIMIT}",
            group_by.limit
        )));
    }
    if has_after {
        return Err(invalid_input(
            "`group_by` cannot be combined with `after`; use `offset` to paginate grouped results",
        ));
    }
    match &group_by.field {
        GroupField::Own(name, kind) => {
            if schema.fields.own.find(name).is_none_or(|(_, k)| k != *kind) {
                return Err(invalid_input(format!(
                    "`group_by` field `{name}` is not a matching filter/number/date field in this index"
                )));
            }
        }
        GroupField::Customer(name) => {
            if schema.fields.customer() != Some(name.as_str()) {
                return Err(invalid_input(format!(
                    "`group_by` field `{name}` is not the `customer` field of this index"
                )));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum GroupKey<'a> {
    Text(Cow<'a, [u8]>),
    Number(u64),
    Customer(u32),
    /// Missing/null own value: unique per document across indexes so never collapsed together.
    Missing(usize, u64),
}

#[cfg(not(target_family = "wasm"))]
enum CustomerRuns {
    One(u32),
    /// Contiguous `(start, end_inclusive, tenant_id)` runs sorted by `start`.
    Runs(Vec<(u32, u32, u32)>),
}

#[cfg(not(target_family = "wasm"))]
impl CustomerRuns {
    fn build(seg: &MmapSegment, ticks: &Ticks<'_>) -> Self {
        let tenants = &seg.roaring().tenants;
        if tenants.is_empty() {
            return Self::One(0);
        }
        if tenants.len() == 1 {
            let (&t, _) = tenants.iter().next().unwrap();
            return Self::One(t);
        }
        let mut runs = Vec::with_capacity(tenants.len());
        for (&tenant, bm) in tenants {
            let mut it = bm.iter();
            while let Some(range) = it.next_range() {
                ticks.tick(1);
                runs.push((*range.start(), *range.end(), tenant));
            }
        }
        runs.sort_unstable_by_key(|&(start, _, _)| start);
        Self::Runs(runs)
    }

    #[inline]
    fn get(&self, doc: u32) -> u32 {
        match self {
            Self::One(t) => *t,
            Self::Runs(runs) => {
                let idx = runs.partition_point(|&(start, _, _)| start <= doc);
                idx.checked_sub(1)
                    .and_then(|i| runs.get(i))
                    .filter(|&&(_, end, _)| doc <= end)
                    .map_or(0, |&(_, _, t)| t)
            }
        }
    }
}

#[cfg(not(target_family = "wasm"))]
enum OwnSlot<'a> {
    Unloaded,
    Missing,
    Ready(Box<FirstValueReader<'a>>),
}

struct GroupResolver<'a> {
    parts: &'a [Part<'a>],
    field: &'a GroupField,
    ticks: Ticks<'a>,
    #[cfg(not(target_family = "wasm"))]
    own_readers: Vec<Vec<OwnSlot<'a>>>,
    #[cfg(not(target_family = "wasm"))]
    customer_runs: Vec<Vec<Option<CustomerRuns>>>,
}

impl<'a> GroupResolver<'a> {
    fn new(parts: &'a [Part<'a>], field: &'a GroupField, ticks: Ticks<'a>) -> Self {
        #[cfg(not(target_family = "wasm"))]
        let (own_readers, customer_runs) = match field {
            GroupField::Own(_, _) => (
                parts
                    .iter()
                    .map(|p| (0..p.segments.len()).map(|_| OwnSlot::Unloaded).collect())
                    .collect(),
                Vec::new(),
            ),
            GroupField::Customer(_) => (
                Vec::new(),
                parts.iter().map(|p| (0..p.segments.len()).map(|_| None).collect()).collect(),
            ),
        };
        Self {
            parts,
            field,
            ticks,
            #[cfg(not(target_family = "wasm"))]
            own_readers,
            #[cfg(not(target_family = "wasm"))]
            customer_runs,
        }
    }

    fn key_of(&mut self, part_idx: usize, hit: &InternalHit) -> GroupKey<'a> {
        self.ticks.tick(1);
        if hit.seg_idx == usize::MAX {
            return self.key_in_memory(part_idx, hit);
        }
        #[cfg(target_family = "wasm")]
        {
            GroupKey::Missing(part_idx, hit.ext_id)
        }
        #[cfg(not(target_family = "wasm"))]
        match self.field {
            GroupField::Customer(_) => {
                let runs = self.customer_runs[part_idx][hit.seg_idx].get_or_insert_with(|| {
                    CustomerRuns::build(&self.parts[part_idx].segments[hit.seg_idx], &self.ticks)
                });
                GroupKey::Customer(runs.get(hit.internal_doc))
            }
            GroupField::Own(name, kind) => {
                let slot = &mut self.own_readers[part_idx][hit.seg_idx];
                if matches!(slot, OwnSlot::Unloaded) {
                    *slot = match self.parts[part_idx].segments[hit.seg_idx]
                        .own()
                        .and_then(|own| own.column_of((name.as_str(), *kind)))
                    {
                        Some(col) => OwnSlot::Ready(Box::new(col.first_reader())),
                        None => OwnSlot::Missing,
                    };
                }
                let OwnSlot::Ready(reader) = slot else {
                    return GroupKey::Missing(part_idx, hit.ext_id);
                };
                match reader.first(hit.internal_doc) {
                    Some(v) if *kind == FieldKind::Text => {
                        GroupKey::Text(Cow::Borrowed(reader.text(v as usize)))
                    }
                    Some(v) => GroupKey::Number((v + 0.0).to_bits()),
                    None => GroupKey::Missing(part_idx, hit.ext_id),
                }
            }
        }
    }

    fn key_in_memory(&self, part_idx: usize, hit: &InternalHit) -> GroupKey<'a> {
        let tables = self.parts[part_idx].l0.read();
        let Some((table, place)) = tables.at(hit.internal_doc) else {
            return GroupKey::Missing(part_idx, hit.ext_id);
        };
        match self.field {
            GroupField::Customer(_) => GroupKey::Customer(table.docs[place].doc.tenant_id),
            GroupField::Own(name, kind) => match table
                .own
                .first_value((name.as_str(), *kind), place)
            {
                Some(OwnFirst::Text(text)) => GroupKey::Text(Cow::Owned(text.as_bytes().to_vec())),
                Some(OwnFirst::Number(n)) => GroupKey::Number((n + 0.0).to_bits()),
                None => GroupKey::Missing(part_idx, hit.ext_id),
            },
        }
    }
}

/// Streaming collapser that accepts hits in exact final rank order and maintains distinct-group
/// counts and the requested page without buffering all matched hits first.
pub(super) struct Collapser<'a> {
    clock: Option<&'a Clock>,
    resolver: GroupResolver<'a>,
    seen: KeyedMap<GroupKey<'a>, usize>,
    groups: Vec<GroupedHit>,
    offset: usize,
    end: usize,
    max_extras: usize,
    pushed: usize,
}

impl<'a> Collapser<'a> {
    pub(super) fn new(
        parts: &'a [Part<'a>],
        group_by: &'a GroupBy,
        offset: usize,
        limit: usize,
    ) -> Self {
        let clock = parts.first().map(|p| p.clock);
        let ticks = Ticks::new(clock.expect("Collapser requires at least one part"));
        Self {
            clock,
            resolver: GroupResolver::new(parts, &group_by.field, ticks),
            seen: KeyedMap::default(),
            groups: Vec::with_capacity(limit.min(1024)),
            offset,
            end: offset.saturating_add(limit),
            max_extras: group_by.limit.saturating_sub(1),
            pushed: 0,
        }
    }

    pub(super) fn push(&mut self, part_idx: usize, hit: InternalHit) {
        self.pushed += 1;
        if self.pushed > MOST_GROUP_CANDIDATES {
            if let Some(clock) = self.clock {
                clock.stop_groups(MOST_GROUP_CANDIDATES);
            }
        }
        let key = self.resolver.key_of(part_idx, &hit);
        if let Some(&slot) = self.seen.get(&key) {
            if slot != usize::MAX {
                let g = &mut self.groups[slot];
                g.group_total += 1;
                if g.extras.len() < self.max_extras {
                    g.extras.push((part_idx, hit));
                }
            }
        } else {
            let group_num = self.seen.len();
            if group_num >= self.offset && group_num < self.end {
                let slot = self.groups.len();
                self.seen.insert(key, slot);
                self.groups.push(GroupedHit {
                    index: part_idx,
                    lead: hit,
                    extras: Vec::new(),
                    group_total: 1,
                });
            } else {
                self.seen.insert(key, usize::MAX);
            }
        }
    }

    pub(super) fn finish(self) -> Collapsed {
        Collapsed { hits: self.groups, total_groups: self.seen.len() as u64 }
    }
}

/// Collapses `ordered` (already in exact final rank order) into distinct groups, paginating
/// distinct groups by `(offset, limit)` and keeping up to `group_by.limit` hits per group.
pub(super) fn collapse(
    parts: &[Part<'_>],
    ordered: impl IntoIterator<Item = (usize, InternalHit)>,
    group_by: &GroupBy,
    offset: usize,
    limit: usize,
) -> Collapsed {
    if parts.is_empty() {
        return Collapsed { hits: Vec::new(), total_groups: 0 };
    }
    let mut collapser = Collapser::new(parts, group_by, offset, limit);
    for (part_idx, hit) in ordered {
        collapser.push(part_idx, hit);
    }
    collapser.finish()
}

/// Hydrates all lead hits and their `group_hits` sub-hits using `read_part` (once per index).
#[cold]
#[inline(never)]
pub(super) fn hydrate_grouped(
    part_count: usize,
    grouped: Vec<GroupedHit>,
    mut read_part: impl FnMut(usize, &[InternalHit]) -> io::Result<Vec<SearchHit>>,
) -> io::Result<(Vec<SearchHit>, Vec<HitGroup>)> {
    if grouped.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut per_part: Vec<Vec<InternalHit>> = (0..part_count).map(|_| Vec::new()).collect();
    for g in &grouped {
        per_part[g.index].push(g.lead);
        for &(ei, ehit) in &g.extras {
            per_part[ei].push(ehit);
        }
    }
    let mut hydrated: Vec<std::iter::Peekable<std::vec::IntoIter<SearchHit>>> =
        Vec::with_capacity(part_count);
    for (part_idx, here) in per_part.into_iter().enumerate() {
        let read = if here.is_empty() { Vec::new() } else { read_part(part_idx, &here)? };
        hydrated.push(read.into_iter().peekable());
    }
    let mut out = Vec::with_capacity(grouped.len());
    let mut groups = Vec::with_capacity(grouped.len());
    for g in grouped {
        let Some(lead) = hydrated[g.index].next_if(|h| h.id == g.lead.ext_id) else {
            // Skip any sub-hits queued for this dropped lead hit so iterators stay aligned.
            for (ei, ehit) in g.extras {
                let _ = hydrated[ei].next_if(|h| h.id == ehit.ext_id);
            }
            continue;
        };
        let mut subs = Vec::with_capacity(g.extras.len());
        for (ei, ehit) in g.extras {
            if let Some(sub) = hydrated[ei].next_if(|h| h.id == ehit.ext_id) {
                subs.push(sub);
            }
        }
        out.push(lead);
        groups.push(HitGroup { group_hits: subs, group_total: g.group_total });
    }
    Ok((out, groups))
}

#[cfg(test)]
mod tests {
    use crate::clock::{is_search_too_large, MOST_GROUP_CANDIDATES};
    use crate::{IndexSchema, SearchBody, SeveralIndexes, TalonEngine};
    use serde_json::{json, Value};

    fn schema_cap() -> IndexSchema {
        serde_json::from_value(json!({
            "fields": {
                "id": "id",
                "title": "title",
                "body": "text",
                "page_url": "filter",
                "priority": "number"
            }
        }))
        .unwrap()
    }

    fn seed(engine: &TalonEngine, start: u64, count: u64) {
        let docs: Vec<Value> = (start..start + count)
            .map(|id| {
                json!({
                    "id": id,
                    "page_url": format!("/g/{}", id % 10),
                    "priority": 1,
                    "title": "common",
                    "body": "common"
                })
            })
            .collect();
        let raw = serde_json::to_vec(&docs).unwrap();
        let parsed = engine.mapper().parse_docs(&raw).unwrap();
        engine.upsert(parsed).unwrap();
    }

    #[test]
    fn group_by_exceeding_candidate_cap_returns_controlled_error() {
        let base = std::env::temp_dir().join(format!(
            "talon_group_cap_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let dir_a = base.join("a");
        let dir_b = base.join("b");
        let dir_c = base.join("c");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        std::fs::create_dir_all(&dir_c).unwrap();

        let eng_a = TalonEngine::create_empty(&dir_a, schema_cap()).unwrap();
        seed(&eng_a, 1, (MOST_GROUP_CANDIDATES + 5) as u64);
        eng_a.flush_l0(1).unwrap();

        let parse = |eng: &TalonEngine, body: Value| {
            serde_json::from_value::<SearchBody>(body)
                .unwrap()
                .into_search_request(eng.mapper())
                .unwrap()
        };

        // Single-index relevance grouped search exceeds cap.
        let rel_req = parse(&eng_a, json!({ "q": "common", "group_by": "page_url" }));
        let err = eng_a.search(&rel_req).unwrap_err();
        assert!(is_search_too_large(&err), "expected search_too_large, got {err}");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        // Single-index own-sorted grouped search exceeds cap.
        let sort_req = parse(
            &eng_a,
            json!({ "q": "common", "sort": ["priority", "id"], "group_by": "page_url" }),
        );
        let err = eng_a.search(&sort_req).unwrap_err();
        assert!(is_search_too_large(&err), "expected search_too_large, got {err}");

        // Narrowing with a filter below the cap succeeds cleanly.
        let narrow_req = parse(
            &eng_a,
            json!({ "q": "common", "filter": { "page_url": "/g/0" }, "group_by": "page_url" }),
        );
        let ok = eng_a.search(&narrow_req).unwrap();
        assert_eq!(ok.total_hits, 1);

        // Multi-index: each index alone is under the cap, combined exceeds the cap.
        let half = (MOST_GROUP_CANDIDATES / 2 + 5) as u64;
        let eng_b = TalonEngine::create_empty(&dir_b, schema_cap()).unwrap();
        let eng_c = TalonEngine::create_empty(&dir_c, schema_cap()).unwrap();
        seed(&eng_b, 1, half);
        eng_b.flush_l0(1).unwrap();
        seed(&eng_c, 100_001, half);
        eng_c.flush_l0(1).unwrap();

        let both = SeveralIndexes::new(vec![("b", &eng_b), ("c", &eng_c)]).unwrap();
        let multi_rel = parse(&eng_b, json!({ "q": "common", "group_by": "page_url" }));
        let err = both.search(&multi_rel).unwrap_err();
        assert!(is_search_too_large(&err), "expected search_too_large, got {err}");

        let multi_sort = parse(
            &eng_b,
            json!({ "q": "common", "sort": ["priority", "id"], "group_by": "page_url" }),
        );
        let err = both.search(&multi_sort).unwrap_err();
        assert!(is_search_too_large(&err), "expected search_too_large, got {err}");

        let _ = std::fs::remove_dir_all(&base);
    }
}

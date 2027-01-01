//! Server-side result collapsing (`group_by`) across L0, segments, and several indexes.
//!
//! Matched hits arrive in final rank order (relevance or `sort`). Each hit's group key is resolved
//! directly from `own` columns, `roaring.tenants`, or L0 tables without reading stored documents.
//! Documents with a missing/`null` value in an own field each form their own singleton group so they
//! are never collapsed together.

use super::cursor::InternalHit;
use super::Part;
use crate::clock::{
    group_cap_error, group_key_bytes_error, Ticks, MAX_GROUP_KEY_BYTES, MOST_GROUP_CANDIDATES,
};
use crate::doc::{GroupBy, GroupField, HitGroup, SearchHit, MAX_GROUP_LIMIT};
use crate::invalid_input;
use crate::keyed::KeyedMap;
use crate::own::file::FirstValueReader;
use crate::own::{FieldKind, OwnFirst};
use crate::schema::IndexSchema;
use crate::segment::{MmapSegment, TenantRuns};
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

enum Seen<'a> {
    Text(KeyedMap<Cow<'a, [u8]>, usize>),
    Number(KeyedMap<u64, usize>),
    Customer(KeyedMap<u32, usize>),
}

impl Seen<'_> {
    fn for_field(field: &GroupField) -> Self {
        match field {
            GroupField::Customer(_) => Self::Customer(KeyedMap::default()),
            GroupField::Own(_, FieldKind::Text) => Self::Text(KeyedMap::default()),
            GroupField::Own(_, FieldKind::Number | FieldKind::Date) => {
                Self::Number(KeyedMap::default())
            }
        }
    }
}

/// Request-wide cap on retained `(start, end, tenant_id)` runs across all segments (~768 KiB in
/// release, ~12 KiB in unit tests).
const MAX_CUSTOMER_RUNS: usize = if cfg!(test) { 1_024 } else { 65_536 };
/// Segments with at most this many distinct customers build `Runs` immediately on first hit.
const SMALL_CUSTOMER_SEG: usize = 64;
/// Higher-cardinality segments only upgrade to `Runs` (while within `remaining_customer_runs`)
/// after this many matched hits land in the segment, so selective queries never allocate
/// O(`tenants.len()`) tables.
const BUILD_CUSTOMER_RUNS_AFTER: u32 = 32;

#[cfg(test)]
thread_local! {
    static LAST_CUSTOMER_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

enum CustomerLookup {
    Unloaded,
    One(u32),
    /// Sparse hits in a high-cardinality segment: resolve directly until enough hits arrive.
    Sparse(u32),
    /// Exceeded the request-wide run budget (or segment already caches `SortRuns`); resolve directly.
    Direct,
    /// Contiguous `(start, end_inclusive, tenant_id)` runs sorted by `start`.
    Runs(Vec<(u32, u32, u32)>),
}

impl CustomerLookup {
    fn try_build_runs(
        tenants: &KeyedMap<u32, roaring::RoaringBitmap>,
        remaining_runs: &mut usize,
        ticks: &Ticks<'_>,
    ) -> Option<Vec<(u32, u32, u32)>> {
        let budget = *remaining_runs;
        if tenants.len() > budget {
            return None;
        }
        let mut runs = Vec::with_capacity(tenants.len());
        for (&tenant, bm) in tenants {
            let mut it = bm.iter();
            while let Some(range) = it.next_range() {
                ticks.tick(1);
                if runs.len() >= budget {
                    return None;
                }
                runs.push((*range.start(), *range.end(), tenant));
            }
        }
        crate::sort::unstable_by(&mut runs, |a, b| a.0.cmp(&b.0));
        *remaining_runs = budget.saturating_sub(runs.len());
        Some(runs)
    }

    #[inline]
    fn find_in_runs(runs: &[(u32, u32, u32)], doc: u32) -> u32 {
        let idx = runs.partition_point(|&(start, _, _)| start <= doc);
        idx.checked_sub(1)
            .and_then(|i| runs.get(i))
            .filter(|&&(_, end, _)| doc <= end)
            .map_or(0, |&(_, _, t)| t)
    }

    fn resolve(
        &mut self,
        seg: &MmapSegment,
        doc: u32,
        remaining_runs: &mut usize,
        ticks: &Ticks<'_>,
    ) -> u32 {
        match self {
            Self::One(t) => *t,
            Self::Runs(runs) => Self::find_in_runs(runs, doc),
            Self::Direct => seg.customer_of_internal_id(doc, ticks),
            Self::Sparse(hits) => {
                *hits += 1;
                if *hits >= BUILD_CUSTOMER_RUNS_AFTER {
                    if let Some(maps) = seg.roaring_if_loaded() {
                        let tenants = &maps.tenants;
                        if tenants.is_empty() {
                            *self = Self::One(0);
                            return 0;
                        }
                        if tenants.len() == 1 {
                            let (&t, _) = tenants.iter().next().unwrap();
                            *self = Self::One(t);
                            return t;
                        }
                        if *remaining_runs > 0 {
                            if let Some(runs) = Self::try_build_runs(tenants, remaining_runs, ticks)
                            {
                                let tenant = Self::find_in_runs(&runs, doc);
                                *self = Self::Runs(runs);
                                return tenant;
                            }
                        }
                    } else if *remaining_runs > 0 {
                        // Cold segment reached `BUILD_CUSTOMER_RUNS_AFTER`: decode only the
                        // leading `tenants` map into bounded runs without populating
                        // `roaring_lazy`.
                        if let Some(decoded) = seg.decode_tenant_runs(remaining_runs, ticks) {
                            return match decoded {
                                TenantRuns::One(t) => {
                                    *self = Self::One(t);
                                    t
                                }
                                TenantRuns::Runs(runs) => {
                                    let tenant = Self::find_in_runs(&runs, doc);
                                    *self = Self::Runs(runs);
                                    tenant
                                }
                            };
                        }
                    }
                    *self = Self::Direct;
                }
                seg.customer_of_internal_id(doc, ticks)
            }
            Self::Unloaded => {
                if seg.has_sort_runs() {
                    *self = Self::Direct;
                    return seg.customer_of_internal_id(doc, ticks);
                }
                // On cold segments (`roaring_lazy` not initialized), resolve sparse hits
                // (`< BUILD_CUSTOMER_RUNS_AFTER`) directly via zero-allocation `stored::customer`
                // without touching `roaring.bin`, and promote at `BUILD_CUSTOMER_RUNS_AFTER` if
                // run budget remains.
                let Some(maps) = seg.roaring_if_loaded() else {
                    *self = if *remaining_runs == 0 { Self::Direct } else { Self::Sparse(1) };
                    return seg.customer_of_internal_id(doc, ticks);
                };
                let tenants = &maps.tenants;
                if tenants.is_empty() {
                    *self = Self::One(0);
                    return 0;
                }
                if tenants.len() == 1 {
                    let (&t, _) = tenants.iter().next().unwrap();
                    *self = Self::One(t);
                    return t;
                }
                if tenants.len() <= SMALL_CUSTOMER_SEG {
                    if let Some(runs) = Self::try_build_runs(tenants, remaining_runs, ticks) {
                        let tenant = Self::find_in_runs(&runs, doc);
                        *self = Self::Runs(runs);
                        return tenant;
                    }
                    *self = Self::Direct;
                    return seg.customer_of_internal_id(doc, ticks);
                }
                *self =
                    if tenants.len() > *remaining_runs { Self::Direct } else { Self::Sparse(1) };
                seg.customer_of_internal_id(doc, ticks)
            }
        }
    }
}

enum OwnSlot<'a> {
    Unloaded,
    Missing,
    Ready(Box<FirstValueReader<'a>>),
}

struct GroupResolver<'a> {
    parts: &'a [Part<'a>],
    field: &'a GroupField,
    ticks: Ticks<'a>,
    own_readers: Vec<Vec<OwnSlot<'a>>>,
    customer_lookups: Vec<Vec<CustomerLookup>>,
    remaining_customer_runs: usize,
}

impl<'a> GroupResolver<'a> {
    fn new(parts: &'a [Part<'a>], field: &'a GroupField, ticks: Ticks<'a>) -> Self {
        let (own_readers, customer_lookups) = match field {
            GroupField::Own(_, _) => (
                parts
                    .iter()
                    .map(|p| (0..p.segments.len()).map(|_| OwnSlot::Unloaded).collect())
                    .collect(),
                Vec::new(),
            ),
            GroupField::Customer(_) => (
                Vec::new(),
                parts
                    .iter()
                    .map(|p| (0..p.segments.len()).map(|_| CustomerLookup::Unloaded).collect())
                    .collect(),
            ),
        };
        Self {
            parts,
            field,
            ticks,
            own_readers,
            customer_lookups,
            remaining_customer_runs: MAX_CUSTOMER_RUNS,
        }
    }

    /// Resolves `hit`'s group key without allocating for repeated L0 text keys or segment keys,
    /// passing the resolved value into `seen` / `groups` under the `MAX_GROUP_KEY_BYTES` budget.
    fn resolve_and_insert(
        &mut self,
        part_idx: usize,
        hit: InternalHit,
        state: &mut CollapseState<'a>,
    ) -> io::Result<()> {
        self.ticks.tick(1);
        if hit.seg_idx == usize::MAX {
            let tables = self.parts[part_idx].l0.read();
            let Some((table, place)) = tables.at(hit.internal_doc) else {
                state.push_missing(part_idx, hit);
                return Ok(());
            };
            return match self.field {
                GroupField::Customer(_) => {
                    state.push_customer(part_idx, hit, table.docs[place].doc.tenant_id);
                    Ok(())
                }
                GroupField::Own(name, kind) => {
                    match table.own.first_value((name.as_str(), *kind), place) {
                        Some(OwnFirst::Text(text)) => {
                            state.push_l0_text(part_idx, hit, text.as_bytes())
                        }
                        Some(OwnFirst::Number(n)) => {
                            state.push_number(part_idx, hit, (n + 0.0).to_bits());
                            Ok(())
                        }
                        None => {
                            state.push_missing(part_idx, hit);
                            Ok(())
                        }
                    }
                }
            };
        }
        match self.field {
            GroupField::Customer(_) => {
                let seg = &self.parts[part_idx].segments[hit.seg_idx];
                let tenant = self.customer_lookups[part_idx][hit.seg_idx].resolve(
                    seg,
                    hit.internal_doc,
                    &mut self.remaining_customer_runs,
                    &self.ticks,
                );
                state.push_customer(part_idx, hit, tenant);
                Ok(())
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
                    state.push_missing(part_idx, hit);
                    return Ok(());
                };
                match reader.first(hit.internal_doc) {
                    Some(v) if *kind == FieldKind::Text => {
                        state.push_borrowed_text(part_idx, hit, reader.text(v as usize))
                    }
                    Some(v) => {
                        state.push_number(part_idx, hit, (v + 0.0).to_bits());
                        Ok(())
                    }
                    None => {
                        state.push_missing(part_idx, hit);
                        Ok(())
                    }
                }
            }
        }
    }
}

struct CollapseState<'a> {
    seen: Seen<'a>,
    groups: Vec<GroupedHit>,
    total_groups: usize,
    offset: usize,
    end: usize,
    max_extras: usize,
    key_bytes: usize,
}

impl<'a> CollapseState<'a> {
    #[inline]
    fn record_existing(&mut self, slot: usize, part_idx: usize, hit: InternalHit) {
        if slot != usize::MAX {
            let g = &mut self.groups[slot];
            g.group_total += 1;
            if g.extras.len() < self.max_extras {
                g.extras.push((part_idx, hit));
            }
        }
    }

    #[inline]
    fn allocate_group(&mut self, part_idx: usize, hit: InternalHit) -> usize {
        let group_num = self.total_groups;
        self.total_groups += 1;
        if group_num >= self.offset && group_num < self.end {
            let slot = self.groups.len();
            self.groups.push(GroupedHit {
                index: part_idx,
                lead: hit,
                extras: Vec::new(),
                group_total: 1,
            });
            slot
        } else {
            usize::MAX
        }
    }

    /// Missing/null own values each form their own singleton group and never enter `seen`.
    #[inline]
    fn push_missing(&mut self, part_idx: usize, hit: InternalHit) {
        let _ = self.allocate_group(part_idx, hit);
    }

    #[inline]
    fn push_number(&mut self, part_idx: usize, hit: InternalHit, key: u64) {
        let Seen::Number(map) = &mut self.seen else {
            self.push_missing(part_idx, hit);
            return;
        };
        if let Some(&slot) = map.get(&key) {
            self.record_existing(slot, part_idx, hit);
        } else {
            let slot = self.allocate_group(part_idx, hit);
            let Seen::Number(map) = &mut self.seen else { unreachable!() };
            map.insert(key, slot);
        }
    }

    #[inline]
    fn push_customer(&mut self, part_idx: usize, hit: InternalHit, key: u32) {
        let Seen::Customer(map) = &mut self.seen else {
            self.push_missing(part_idx, hit);
            return;
        };
        if let Some(&slot) = map.get(&key) {
            self.record_existing(slot, part_idx, hit);
        } else {
            let slot = self.allocate_group(part_idx, hit);
            let Seen::Customer(map) = &mut self.seen else { unreachable!() };
            map.insert(key, slot);
        }
    }

    #[inline]
    fn push_borrowed_text(
        &mut self,
        part_idx: usize,
        hit: InternalHit,
        bytes: &'a [u8],
    ) -> io::Result<()> {
        let Seen::Text(map) = &mut self.seen else {
            self.push_missing(part_idx, hit);
            return Ok(());
        };
        if let Some(&slot) = map.get(bytes) {
            self.record_existing(slot, part_idx, hit);
            return Ok(());
        }
        let next_bytes = self.key_bytes.saturating_add(bytes.len());
        if next_bytes > MAX_GROUP_KEY_BYTES {
            return Err(group_key_bytes_error(MAX_GROUP_KEY_BYTES));
        }
        self.key_bytes = next_bytes;
        let slot = self.allocate_group(part_idx, hit);
        let Seen::Text(map) = &mut self.seen else { unreachable!() };
        map.insert(Cow::Borrowed(bytes), slot);
        Ok(())
    }

    /// Borrows `bytes` from the L0 read guard for the lookup so repeated L0 text keys allocate
    /// zero bytes, and checks `MAX_GROUP_KEY_BYTES` before copying any new distinct key.
    #[inline]
    fn push_l0_text(&mut self, part_idx: usize, hit: InternalHit, bytes: &[u8]) -> io::Result<()> {
        let Seen::Text(map) = &mut self.seen else {
            self.push_missing(part_idx, hit);
            return Ok(());
        };
        if let Some(&slot) = map.get(bytes) {
            self.record_existing(slot, part_idx, hit);
            return Ok(());
        }
        let next_bytes = self.key_bytes.saturating_add(bytes.len());
        if next_bytes > MAX_GROUP_KEY_BYTES {
            return Err(group_key_bytes_error(MAX_GROUP_KEY_BYTES));
        }
        self.key_bytes = next_bytes;
        let owned = Cow::Owned(bytes.to_vec());
        let slot = self.allocate_group(part_idx, hit);
        let Seen::Text(map) = &mut self.seen else { unreachable!() };
        map.insert(owned, slot);
        Ok(())
    }
}

/// Streaming collapser that accepts hits in exact final rank order and maintains distinct-group
/// counts and the requested page without buffering all matched hits first.
pub(super) struct Collapser<'a> {
    resolver: GroupResolver<'a>,
    state: CollapseState<'a>,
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
            resolver: GroupResolver::new(parts, &group_by.field, ticks),
            state: CollapseState {
                seen: Seen::for_field(&group_by.field),
                groups: Vec::with_capacity(limit.min(1024)),
                total_groups: 0,
                offset,
                end: offset.saturating_add(limit),
                max_extras: group_by.limit.saturating_sub(1),
                key_bytes: 0,
            },
            pushed: 0,
        }
    }

    pub(super) fn push(&mut self, part_idx: usize, hit: InternalHit) -> io::Result<()> {
        self.pushed += 1;
        if self.pushed > MOST_GROUP_CANDIDATES {
            return Err(group_cap_error(MOST_GROUP_CANDIDATES));
        }
        self.resolver.resolve_and_insert(part_idx, hit, &mut self.state)
    }

    pub(super) fn finish(self) -> Collapsed {
        #[cfg(test)]
        LAST_CUSTOMER_RUNS
            .set(MAX_CUSTOMER_RUNS.saturating_sub(self.resolver.remaining_customer_runs));
        Collapsed { hits: self.state.groups, total_groups: self.state.total_groups as u64 }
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
) -> io::Result<Collapsed> {
    if parts.is_empty() {
        return Ok(Collapsed { hits: Vec::new(), total_groups: 0 });
    }
    let mut collapser = Collapser::new(parts, group_by, offset, limit);
    for (part_idx, hit) in ordered {
        collapser.push(part_idx, hit)?;
    }
    Ok(collapser.finish())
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
        std::fs::create_dir_all(&dir_a).unwrap();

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

        // Narrowing with a filter below the cap succeeds cleanly (including with facets whose
        // unfiltered corpus exceeds the cap).
        let narrow_req = parse(
            &eng_a,
            json!({
                "q": "common",
                "filter": { "page_url": "/g/0" },
                "facets": ["page_url"],
                "group_by": "page_url"
            }),
        );
        let ok = eng_a.search(&narrow_req).unwrap();
        assert_eq!(ok.total_hits, 1);
        assert!(ok.counts.is_some());

        // In-memory L0-only index (same execution path as WASM `createEmpty`): exceeding the cap
        // returns `invalid_request` through `command::run` without unwinding, leaving the index
        // intact and usable for the next query.
        let dir_mem = base.join("mem");
        std::fs::create_dir_all(&dir_mem).unwrap();
        let eng_mem = TalonEngine::create_empty(&dir_mem, schema_cap()).unwrap();
        seed(&eng_mem, 1, (MOST_GROUP_CANDIDATES + 5) as u64);
        let cmd_over = r#"{"op":"search","q":"common","group_by":"page_url"}"#;
        let err_json: Value = serde_json::from_slice(&crate::command::run(
            &eng_mem,
            eng_mem.mapper().for_javascript(),
            cmd_over,
        ))
        .unwrap();
        assert_eq!(err_json["ok"], false);
        assert_eq!(err_json["code"], "invalid_request");
        assert!(
            err_json["error"].as_str().unwrap_or_default().contains("matched more than"),
            "unexpected error: {err_json}"
        );
        let cmd_ok =
            r#"{"op":"search","q":"common","filter":{"page_url":"/g/0"},"group_by":"page_url"}"#;
        let ok_json: Value = serde_json::from_slice(&crate::command::run(
            &eng_mem,
            eng_mem.mapper().for_javascript(),
            cmd_ok,
        ))
        .unwrap();
        assert_eq!(ok_json["ok"], true);
        assert_eq!(ok_json["search"]["total_hits"], 1);

        // Multi-index: each index alone is well under the cap, combined exceeds the shared budget.
        let third = (MOST_GROUP_CANDIDATES / 3 + 5) as u64;
        let mut multi_engines = Vec::new();
        for idx in 0..6u64 {
            let d = base.join(format!("m{idx}"));
            std::fs::create_dir_all(&d).unwrap();
            let eng = TalonEngine::create_empty(&d, schema_cap()).unwrap();
            seed(&eng, idx * 100_000 + 1, third);
            eng.flush_l0(1).unwrap();
            multi_engines.push(eng);
        }
        let names = ["m0", "m1", "m2", "m3", "m4", "m5"];
        let both = SeveralIndexes::new(
            names.iter().copied().zip(multi_engines.iter()).collect::<Vec<_>>(),
        )
        .unwrap();
        let multi_rel = parse(&multi_engines[0], json!({ "q": "common", "group_by": "page_url" }));
        let err = both.search(&multi_rel).unwrap_err();
        assert!(is_search_too_large(&err), "expected search_too_large, got {err}");

        let multi_sort = parse(
            &multi_engines[0],
            json!({ "q": "common", "sort": ["priority", "id"], "group_by": "page_url" }),
        );
        let err = both.search(&multi_sort).unwrap_err();
        assert!(is_search_too_large(&err), "expected search_too_large, got {err}");

        // Narrowed multi-index grouped query succeeds right after overflow.
        let multi_ok = parse(
            &multi_engines[0],
            json!({
                "q": "common",
                "filter": { "page_url": "/g/0" },
                "group_by": "page_url"
            }),
        );
        assert_eq!(both.search(&multi_ok).unwrap().total_hits, 1);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn search_response_direct_serde_round_trips_grouped_and_ungrouped() {
        let dir = std::env::temp_dir().join(format!(
            "talon_group_serde_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let eng = TalonEngine::create_empty(&dir, schema_cap()).unwrap();
        let docs = serde_json::to_vec(&json!([
            { "id": 1, "page_url": "/a", "priority": 10, "title": "alpha alpha", "body": "alpha" },
            { "id": 2, "page_url": "/a", "priority": 5, "title": "other", "body": "alpha" },
            { "id": 3, "page_url": "/b", "priority": 1, "title": "alpha", "body": "alpha" }
        ]))
        .unwrap();
        eng.upsert(eng.mapper().parse_docs(&docs).unwrap()).unwrap();

        let grouped_req = serde_json::from_value::<SearchBody>(json!({
            "q": "alpha",
            "group_by": { "field": "page_url", "limit": 2 }
        }))
        .unwrap()
        .into_search_request(eng.mapper())
        .unwrap();
        let grouped = eng.search(&grouped_req).unwrap();
        let val = serde_json::to_value(&grouped).unwrap();
        assert_eq!(val["total_hits"], 2);
        let a_hit = val["hits"].as_array().unwrap().iter().find(|h| h["id"] == 1).unwrap();
        assert_eq!(a_hit["group_total"], 2);
        assert_eq!(a_hit["group_hits"].as_array().unwrap().len(), 1);
        assert_eq!(a_hit["group_hits"][0]["id"], 2);
        let b_hit = val["hits"].as_array().unwrap().iter().find(|h| h["id"] == 3).unwrap();
        assert_eq!(b_hit["group_total"], 1);
        assert!(b_hit.get("group_hits").is_none());

        let round_tripped: crate::SearchResponse = serde_json::from_value(val).unwrap();
        assert_eq!(round_tripped.total_hits, 2);
        assert_eq!(round_tripped.hits.len(), 2);
        let rt_groups = round_tripped.groups.as_deref().expect("groups restored");
        assert_eq!(rt_groups.len(), 2);
        let a_pos = round_tripped.hits.iter().position(|h| h.id == 1).unwrap();
        assert_eq!(rt_groups[a_pos].group_total, 2);
        assert_eq!(rt_groups[a_pos].group_hits.len(), 1);
        assert_eq!(rt_groups[a_pos].group_hits[0].id, 2);

        let plain_req = serde_json::from_value::<SearchBody>(json!({ "q": "alpha" }))
            .unwrap()
            .into_search_request(eng.mapper())
            .unwrap();
        let plain = eng.search(&plain_req).unwrap();
        let plain_val = serde_json::to_value(&plain).unwrap();
        for hit in plain_val["hits"].as_array().unwrap() {
            assert!(hit.get("group_total").is_none());
            assert!(hit.get("group_hits").is_none());
        }
        let plain_rt: crate::SearchResponse = serde_json::from_value(plain_val).unwrap();
        assert!(plain_rt.groups.is_none());
        assert_eq!(plain_rt.hits.len(), 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn grouped_sorted_many_small_ties_runs_in_one_pass_with_exact_order() {
        let dir = std::env::temp_dir().join(format!(
            "talon_group_ties_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let eng = TalonEngine::create_empty(&dir, schema_cap()).unwrap();
        let pairs = (MOST_GROUP_CANDIDATES / 2) as u64; // 10,000 paired ties = 20,000 docs
        let mut docs = Vec::with_capacity((pairs * 2) as usize);
        for p in 0..pairs {
            // Lower-ranked doc inserted first with lower ID; higher-ranked doc has title match.
            docs.push(json!({
                "id": p * 2 + 1,
                "page_url": format!("/p/{p}"),
                "priority": p,
                "title": "misc",
                "body": "needle filler filler filler filler"
            }));
            docs.push(json!({
                "id": p * 2 + 2,
                "page_url": format!("/p/{p}"),
                "priority": p,
                "title": "needle needle",
                "body": "needle"
            }));
        }
        let raw = serde_json::to_vec(&docs).unwrap();
        eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
        eng.flush_l0(1).unwrap();

        let req = serde_json::from_value::<SearchBody>(json!({
            "q": "needle",
            "sort": ["priority"],
            "group_by": { "field": "page_url", "limit": 2 },
            "limit": 20
        }))
        .unwrap()
        .into_search_request(eng.mapper())
        .unwrap();
        let started = std::time::Instant::now();
        let resp = eng.search(&req).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(resp.total_hits, pairs);
        assert_eq!(resp.hits.len(), 20);
        let groups = resp.groups.as_deref().unwrap();
        for p in 0..20usize {
            // Stronger title match (`p * 2 + 2`) must lead each tied pair; weaker doc in group_hits.
            assert_eq!(resp.hits[p].id, (p as u64) * 2 + 2);
            assert_eq!(groups[p].group_total, 2);
            assert_eq!(groups[p].group_hits.len(), 1);
            assert_eq!(groups[p].group_hits[0].id, (p as u64) * 2 + 1);
        }
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "10k paired ties took too long: {elapsed:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paged_hit_iterators_reject_group_by() {
        let dir = std::env::temp_dir().join(format!(
            "talon_group_pages_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let eng = TalonEngine::create_empty(&dir, schema_cap()).unwrap();
        seed(&eng, 1, 5);

        let base_req = serde_json::from_value::<SearchBody>(json!({
            "q": "common",
            "group_by": "page_url"
        }))
        .unwrap()
        .into_search_request(eng.mapper())
        .unwrap();

        let err = eng.first_hits(base_req.clone(), Some(2)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("paged hit iterators"), "{err}");

        let mut scored_req = serde_json::from_value::<SearchBody>(json!({
            "q": "common",
            "sort": ["priority"],
            "group_by": "page_url"
        }))
        .unwrap()
        .into_search_request(eng.mapper())
        .unwrap();
        scored_req.need_scores = true;
        let err = eng.first_hits(scored_req, Some(2)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("paged hit iterators"), "{err}");

        let state = eng.state().unwrap();
        let err = eng
            .first_hits_by(state.clone(), base_req.clone(), &|h| h.id.to_string(), false)
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("paged hit iterators"), "{err}");

        let err = eng.first_hits_in(state, base_req, Some(0)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("paged hit iterators"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn customer_group_lookup_bounds_retained_runs_for_sparse_and_dense_queries() {
        let dir = std::env::temp_dir().join(format!(
            "talon_group_cust_runs_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let schema: IndexSchema = serde_json::from_value(json!({
            "fields": {
                "id": "id",
                "title": "title",
                "body": "text",
                "customer": "customer"
            }
        }))
        .unwrap();

        // 4 flushed segments, each with 600 distinct customers (2,400 total > MAX_CUSTOMER_RUNS=1024).
        let eng = TalonEngine::create_empty(&dir.join("high"), schema.clone()).unwrap();
        for seg in 0..4u64 {
            let docs: Vec<Value> = (0..600u64)
                .map(|i| {
                    let id = seg * 1_000 + i + 1;
                    let customer = if i == 0 { 42 } else { 10_000 + seg * 1_000 + i };
                    let text = if i == 0 { "needle common" } else { "common" };
                    json!({ "id": id, "customer": customer, "title": text, "body": text })
                })
                .collect();
            let raw = serde_json::to_vec(&docs).unwrap();
            eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
            eng.flush_l0(1).unwrap();
        }
        let parse = |e: &TalonEngine, body: Value| {
            serde_json::from_value::<SearchBody>(body)
                .unwrap()
                .into_search_request(e.mapper())
                .unwrap()
        };

        // Selective query (1 hit per segment out of 600 customers/segment): 0 runs retained!
        let sparse_req = parse(
            &eng,
            json!({ "q": "needle", "group_by": { "field": "customer", "limit": 5 }, "limit": 10 }),
        );
        let sparse = eng.search(&sparse_req).unwrap();
        assert_eq!(sparse.total_hits, 1);
        assert_eq!(sparse.groups.as_deref().unwrap()[0].group_total, 4);
        assert_eq!(sparse.groups.as_deref().unwrap()[0].group_hits.len(), 3);
        assert_eq!(
            super::LAST_CUSTOMER_RUNS.get(),
            0,
            "selective query must not retain per-customer runs for nonmatching customers"
        );

        // Dense query (all 2,400 docs across 2,397 distinct customers): retained runs strictly
        // capped at MAX_CUSTOMER_RUNS across all segments while results remain exact.
        let dense_req = parse(
            &eng,
            json!({ "q": "common", "group_by": { "field": "customer", "limit": 2 }, "limit": 10 }),
        );
        let dense = eng.search(&dense_req).unwrap();
        assert_eq!(dense.total_hits, 2_397);
        assert!(
            super::LAST_CUSTOMER_RUNS.get() <= super::MAX_CUSTOMER_RUNS,
            "retained runs {} exceeded cap {}",
            super::LAST_CUSTOMER_RUNS.get(),
            super::MAX_CUSTOMER_RUNS
        );

        // Dense small-tenant segment (16 customers, 320 docs): uses compact Runs table (<= 16 runs).
        let eng_small = TalonEngine::create_empty(&dir.join("small"), schema.clone()).unwrap();
        let small_docs: Vec<Value> = (1..=320u64)
            .map(|id| {
                json!({ "id": id, "customer": (id % 16) + 1, "title": "common", "body": "common" })
            })
            .collect();
        let raw = serde_json::to_vec(&small_docs).unwrap();
        eng_small.upsert(eng_small.mapper().parse_docs(&raw).unwrap()).unwrap();
        eng_small.flush_l0(1).unwrap();
        let small_req = parse(
            &eng_small,
            json!({ "q": "common", "group_by": { "field": "customer", "limit": 2 }, "limit": 20 }),
        );
        let small = eng_small.search(&small_req).unwrap();
        assert_eq!(small.total_hits, 16);
        assert_eq!(small.groups.as_deref().unwrap()[0].group_total, 20);
        assert!(super::LAST_CUSTOMER_RUNS.get() <= 16);

        // Freshly reopened high-cardinality segments stay cold (`roaring_lazy` uninitialized) for
        // 0-match, 1-hit, and >= 32-hit (31, 32, 33) customer-grouped queries.
        drop(eng);
        let cold = TalonEngine::open(&dir.join("high")).unwrap();
        assert!(cold.snap.load().segments().iter().all(|s| s.roaring_if_loaded().is_none()));

        let zero_req =
            parse(&cold, json!({ "q": "no_such_term_xyz", "group_by": "customer", "limit": 10 }));
        assert_eq!(cold.search(&zero_req).unwrap().total_hits, 0);
        assert!(
            cold.snap.load().segments().iter().all(|s| s.roaring_if_loaded().is_none()),
            "0-match customer-grouped query must not initialize roaring_lazy on cold segments"
        );

        let cold_sparse = cold.search(&sparse_req).unwrap();
        assert_eq!(cold_sparse.total_hits, 1);
        assert_eq!(cold_sparse.groups.as_deref().unwrap()[0].group_total, 4);
        assert_eq!(super::LAST_CUSTOMER_RUNS.get(), 0);
        assert!(
            cold.snap.load().segments().iter().all(|s| s.roaring_if_loaded().is_none()),
            "1-hit/segment customer-grouped query must not initialize roaring_lazy on cold segments"
        );

        // High-cardinality single segment with 600 distinct customers; queries matching 31, 32,
        // and 33 docs (straddling `BUILD_CUSTOMER_RUNS_AFTER = 32`) must return exact groups and
        // leave `roaring_lazy` uninitialized on a freshly reopened segment.
        let cold_32_dir = dir.join("cold_32");
        let eng_32 = TalonEngine::create_empty(&cold_32_dir, schema).unwrap();
        let docs_32: Vec<Value> = (0..600u64)
            .map(|i| {
                let mut terms = vec!["all600"];
                if i < 31 {
                    terms.push("hit31");
                }
                if i < 32 {
                    terms.push("hit32");
                }
                if i < 33 {
                    terms.push("hit33");
                }
                let customer = if i < 33 { (i % 11) + 1 } else { 1_000 + i };
                let text = terms.join(" ");
                json!({ "id": i + 1, "customer": customer, "title": text, "body": text })
            })
            .collect();
        let raw = serde_json::to_vec(&docs_32).unwrap();
        eng_32.upsert(eng_32.mapper().parse_docs(&raw).unwrap()).unwrap();
        eng_32.flush_l0(1).unwrap();
        drop(eng_32);

        let reopened_32 = TalonEngine::open(&cold_32_dir).unwrap();
        assert!(reopened_32.snap.load().segments().iter().all(|s| s.roaring_if_loaded().is_none()));
        for (term, expected_groups, expected_total_docs, expects_promotion) in
            [("hit31", 11u64, 31u64, false), ("hit32", 11, 32, true), ("hit33", 11, 33, true)]
        {
            let req = parse(
                &reopened_32,
                json!({
                    "q": term,
                    "group_by": { "field": "customer", "limit": 5 },
                    "limit": 20
                }),
            );
            crate::segment::reset_roaring_decodes();
            let resp = reopened_32.search(&req).unwrap();
            assert_eq!(resp.total_hits, expected_groups, "{term}");
            let sum_totals: u64 =
                resp.groups.as_deref().unwrap().iter().map(|g| g.group_total).sum();
            assert_eq!(sum_totals, expected_total_docs, "{term}");
            if expects_promotion {
                assert!(
                    super::LAST_CUSTOMER_RUNS.get() > 0
                        && super::LAST_CUSTOMER_RUNS.get() <= super::MAX_CUSTOMER_RUNS,
                    "{term}: expected promoted runs within cap, got {}",
                    super::LAST_CUSTOMER_RUNS.get()
                );
                assert_eq!(crate::segment::roaring_decodes(), 1, "{term}");
            } else {
                assert_eq!(super::LAST_CUSTOMER_RUNS.get(), 0, "{term}");
                assert_eq!(crate::segment::roaring_decodes(), 0, "{term}");
            }
            assert!(
                reopened_32.snap.load().segments().iter().all(|s| s.roaring_if_loaded().is_none()),
                "{term}: customer-grouped query must not initialize roaring_lazy on cold segment"
            );
            assert!(
                reopened_32.snap.load().segments().iter().all(|s| !s.sort_runs_initialized()),
                "{term}: customer-grouped query must not initialize sort_runs on cold segment"
            );
        }

        // Warm segments (where `roaring()` is already loaded and `sort_runs` is absent) still
        // promote dense queries within `MAX_CUSTOMER_RUNS` and skip run allocation for sparse
        // (< 32 hit) queries.
        for seg in reopened_32.snap.load().segments() {
            let _ = seg.roaring();
        }
        let warm_sparse_req = parse(
            &reopened_32,
            json!({ "q": "hit31", "group_by": { "field": "customer", "limit": 5 }, "limit": 20 }),
        );
        assert_eq!(reopened_32.search(&warm_sparse_req).unwrap().total_hits, 11);
        assert_eq!(super::LAST_CUSTOMER_RUNS.get(), 0);
        let warm_dense_req = parse(
            &reopened_32,
            json!({ "q": "all600", "group_by": { "field": "customer", "limit": 2 }, "limit": 20 }),
        );
        let warm_dense = reopened_32.search(&warm_dense_req).unwrap();
        assert_eq!(warm_dense.total_hits, 578);
        assert!(super::LAST_CUSTOMER_RUNS.get() > 0);
        assert!(super::LAST_CUSTOMER_RUNS.get() <= super::MAX_CUSTOMER_RUNS);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn grouped_candidate_cap_stops_collectors_before_buffering_excess_matches() {
        let dir = std::env::temp_dir().join(format!(
            "talon_group_hw_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cap = MOST_GROUP_CANDIDATES as u64;
        let parse = |eng: &TalonEngine, body: Value| {
            serde_json::from_value::<SearchBody>(body)
                .unwrap()
                .into_search_request(eng.mapper())
                .unwrap()
        };

        // 1. Sorted L0 match-all: cap - 1 and cap succeed; cap + 1 and 2 * cap fail with
        // InvalidInput without pushing past `cap` entries into L0 slots or Page buffers.
        let l0_eng = TalonEngine::create_empty(&dir.join("l0"), schema_cap()).unwrap();
        let seed_range = |eng: &TalonEngine, start: u64, count: u64| {
            let docs: Vec<Value> = (start..start + count)
                .map(|id| {
                    json!({
                        "id": id,
                        "page_url": format!("/g/{}", id % 10),
                        "priority": id,
                        "title": "alpha beta gamma",
                        "body": "alpha beta gamma"
                    })
                })
                .collect();
            let raw = serde_json::to_vec(&docs).unwrap();
            eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
        };
        let l0_req = parse(
            &l0_eng,
            json!({
                "query": { "kind": "match_all" },
                "sort": ["priority"],
                "group_by": "page_url",
                "limit": 5
            }),
        );
        seed_range(&l0_eng, 1, cap - 1);
        assert_eq!(l0_eng.search(&l0_req).unwrap().total_hits, 10);

        seed_range(&l0_eng, cap, 1);
        assert_eq!(l0_eng.search(&l0_req).unwrap().total_hits, 10);

        seed_range(&l0_eng, cap + 1, 1);
        crate::memtable::reset_l0_high_water();
        let err = l0_eng.search(&l0_req).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(is_search_too_large(&err), "{err}");
        let (slots_hw, page_hw) = crate::memtable::l0_high_water();
        assert!(slots_hw <= MOST_GROUP_CANDIDATES, "L0 slots buffered {slots_hw} > {cap}");
        assert!(page_hw <= MOST_GROUP_CANDIDATES, "L0 page buffered {page_hw} > {cap}");

        // Much larger input (2 * cap): high-water mark stays strictly <= cap.
        seed_range(&l0_eng, cap + 2, cap);
        crate::memtable::reset_l0_high_water();
        let err = l0_eng.search(&l0_req).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(is_search_too_large(&err), "{err}");
        let (slots_hw, page_hw) = crate::memtable::l0_high_water();
        assert!(slots_hw <= MOST_GROUP_CANDIDATES, "L0 slots buffered {slots_hw} > {cap}");
        assert!(page_hw <= MOST_GROUP_CANDIDATES, "L0 page buffered {page_hw} > {cap}");

        // 2. Flushed 3-term proximity query (`search_and_boosted` `found` buffer): cap - 1 and cap
        // succeed; cap + 1 and 2 * cap return InvalidInput without buffering beyond `cap` entries.
        let prox_req_of = |eng: &TalonEngine| {
            parse(
                eng,
                json!({
                    "q": "alpha beta gamma",
                    "default_operator": "and",
                    "enable_proximity_boost": true,
                    "group_by": "page_url",
                    "limit": 5
                }),
            )
        };
        for (label, count, expect_ok) in [
            ("cap_minus_1", cap - 1, true),
            ("cap_exact", cap, true),
            ("cap_plus_1", cap + 1, false),
            ("double_cap", cap * 2, false),
        ] {
            let eng = TalonEngine::create_empty(&dir.join(label), schema_cap()).unwrap();
            seed_range(&eng, 1, count);
            eng.flush_l0(1).unwrap();
            let req = prox_req_of(&eng);
            crate::query::scorers::reset_prox_high_water();
            let res = eng.search(&req);
            if expect_ok {
                assert_eq!(res.unwrap().total_hits, 10, "{label}");
            } else {
                let err = res.unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{label}");
                assert!(is_search_too_large(&err), "{label}: {err}");
                let hw = crate::query::scorers::prox_high_water();
                assert!(
                    hw <= MOST_GROUP_CANDIDATES,
                    "{label}: proximity `found` buffered {hw} > {cap}"
                );
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn combined_and_single_scan_stop_immediately_on_candidate_overflow() {
        let dir = std::env::temp_dir().join(format!(
            "talon_group_stop_early_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cap = MOST_GROUP_CANDIDATES as u64;
        let window_docs = crate::query::WINDOW as u64;
        let multi_window = window_docs * 3; // 3 full windows (12,288 docs)
        let parse = |eng: &TalonEngine, body: Value| {
            serde_json::from_value::<SearchBody>(body)
                .unwrap()
                .into_search_request(eng.mapper())
                .unwrap()
        };
        let seed_docs = |eng: &TalonEngine, start: u64, count: u64| {
            let docs: Vec<Value> = (start..start + count)
                .map(|id| {
                    json!({
                        "id": id,
                        "page_url": format!("/g/{}", id % 10),
                        "priority": id,
                        "title": "alpha",
                        "body": "alpha beta"
                    })
                })
                .collect();
            let raw = serde_json::to_vec(&docs).unwrap();
            eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
        };

        // 1. Combined query over two segments: seg 0 consumes `cap - 1` slots (5 windows), leaving
        //    EXACTLY 1 slot for seg 1 (3 full windows). `Reader::walk` must stop on the 2nd match
        //    in window 0 of seg 1 without visiting windows 1 or 2 of seg 1.
        let eng_seg = TalonEngine::create_empty(&dir.join("comb_seg"), schema_cap()).unwrap();
        seed_docs(&eng_seg, 1, cap - 1);
        eng_seg.flush_l0(1).unwrap();
        seed_docs(&eng_seg, cap, multi_window);
        eng_seg.flush_l0(1).unwrap();
        assert_eq!(eng_seg.snap.load().segments().len(), 2);

        let combined_req = parse(
            &eng_seg,
            json!({
                "query": {
                    "kind": "combined",
                    "all": [
                        { "kind": "terms", "terms": ["alpha"] },
                        { "kind": "terms", "terms": ["beta"] }
                    ]
                },
                "group_by": "page_url",
                "limit": 5
            }),
        );
        let seg0_windows = (cap - 1).div_ceil(window_docs) as usize;
        crate::query::combined::reset_combined_windows_visited();
        let err = eng_seg.search(&combined_req).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(is_search_too_large(&err), "{err}");
        assert_eq!(
            crate::query::combined::combined_windows_visited(),
            seg0_windows + 1,
            "combined segment walk must stop on window 0 of seg 1 instead of visiting all 3 windows"
        );

        // 2. Combined query with seg 0 consuming `cap - 1` slots and L0 holding 3 full windows:
        //    `combined::search_memory` must stop on window 0 of L0 without visiting windows 1..2.
        let eng_l0 = TalonEngine::create_empty(&dir.join("comb_l0"), schema_cap()).unwrap();
        seed_docs(&eng_l0, 1, cap - 1);
        eng_l0.flush_l0(1).unwrap();
        seed_docs(&eng_l0, cap, multi_window);

        crate::query::combined::reset_combined_windows_visited();
        let err = eng_l0.search(&combined_req).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(is_search_too_large(&err), "{err}");
        assert_eq!(
            crate::query::combined::combined_windows_visited(),
            seg0_windows + 1,
            "combined L0 walk must stop on window 0 instead of visiting all 3 windows"
        );

        // 3. Single-list `scan!` in `search_l1_terms_general` (`field_mask: text` = `FieldMask::Body`):
        //    with seg 0 consuming `cap - 1` slots and seg 1 holding 3 windows, `scan!` breaks on
        //    the 2nd match of seg 1 (`cap + 1` total evaluated docs, not `cap - 1 + 12,288`).
        let body_req = parse(
            &eng_seg,
            json!({
                "query": {
                    "kind": "terms",
                    "terms": ["beta"],
                    "field_mask": "text"
                },
                "group_by": "page_url",
                "limit": 5
            }),
        );
        crate::query::scorers::reset_single_scan_visited();
        let err = eng_seg.search(&body_req).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(is_search_too_large(&err), "{err}");
        assert_eq!(
            crate::query::scorers::single_scan_visited(),
            MOST_GROUP_CANDIDATES + 1,
            "single-list scan! must stop immediately on the (cap + 1)-th match"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn grouped_segment_scorers_bound_collectors_and_wide_or_to_remaining_budget() {
        let dir = std::env::temp_dir().join(format!(
            "talon_group_seg_hw_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cap = MOST_GROUP_CANDIDATES as u64;
        let parse = |eng: &TalonEngine, body: Value| {
            serde_json::from_value::<SearchBody>(body)
                .unwrap()
                .into_search_request(eng.mapper())
                .unwrap()
        };
        let wide_terms: Vec<String> = (0..70).map(|i| format!("w{i}")).collect();

        // Helper: seed docs matching single term `common` AND rotating across 70 wide-OR terms
        // (`w0`..`w69`) so `SegmentScores::if_smaller` (> 64 lists) would trigger on ungrouped
        // searches.
        let seed_docs = |eng: &TalonEngine, start: u64, count: u64| {
            let docs: Vec<Value> = (start..start + count)
                .map(|id| {
                    let w = format!("w{}", id % 70);
                    json!({
                        "id": id,
                        "page_url": format!("/g/{}", id % 10),
                        "priority": id,
                        "title": format!("common {w}"),
                        "body": format!("common paira pairb {w}")
                    })
                })
                .collect();
            let raw = serde_json::to_vec(&docs).unwrap();
            eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
        };

        // 1. Flushed sorted single-term query (`search_l1_terms_general` -> `docs_with_any_capped`),
        //    flushed single-term with facets (`search_single_term` -> `docs_with_any_capped`),
        //    flushed 2-term proximity (`search_l1_metas_scored`), and flushed wide OR (`search_or_exact`
        //    with > 64 terms): cap - 1 and cap succeed; cap + 1 and cap + 5,000 overflow without
        //    buffering beyond `cap` or allocating whole-segment `SegmentScores`.
        for (label, count, expect_ok) in [
            ("single_cap_minus_1", cap - 1, true),
            ("single_cap", cap, true),
            ("single_cap_plus_1", cap + 1, false),
            ("single_cap_plus_5000", cap + 5_000, false),
        ] {
            let eng = TalonEngine::create_empty(&dir.join(label), schema_cap()).unwrap();
            seed_docs(&eng, 1, count);
            eng.flush_l0(1).unwrap();

            // 1a. Flushed sorted single-term (`sort_by: IdAsc`)
            let mut sorted_req =
                parse(&eng, json!({ "q": "common", "group_by": "page_url", "limit": 5 }));
            sorted_req.sort_by = crate::SortBy::IdAsc;
            crate::query::filter::reset_collector_high_water();
            let res = eng.search(&sorted_req);
            if expect_ok {
                assert_eq!(res.unwrap().total_hits, 10, "{label} sorted");
            } else {
                let err = res.unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{label} sorted");
                assert!(is_search_too_large(&err), "{label} sorted: {err}");
                let hw = crate::query::filter::collector_high_water();
                assert!(
                    hw <= MOST_GROUP_CANDIDATES,
                    "{label} sorted single-term buffered {hw} > {cap}"
                );
            }

            // 1b. Flushed wide OR (70 terms, with facets so DocCollector is active too)
            let wide_req = parse(
                &eng,
                json!({
                    "query": {
                        "kind": "terms",
                        "terms": wide_terms,
                        "require_all": false
                    },
                    "facets": ["page_url"],
                    "group_by": "page_url",
                    "limit": 5
                }),
            );
            crate::query::filter::reset_collector_high_water();
            crate::query::scorers::reset_segment_scores_high_water();
            let res = eng.search(&wide_req);
            if expect_ok {
                assert_eq!(res.unwrap().total_hits, 10, "{label} wide_or");
            } else {
                let err = res.unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{label} wide_or");
                assert!(is_search_too_large(&err), "{label} wide_or: {err}");
                assert_eq!(
                    crate::query::scorers::segment_scores_high_water(),
                    0,
                    "{label} wide_or must route through bounded windows instead of SegmentScores"
                );
                let hw = crate::query::filter::collector_high_water();
                assert!(hw <= MOST_GROUP_CANDIDATES, "{label} wide_or buffered {hw} > {cap}");
            }

            // 1c. Flushed single-term with facets (`search_single_term` line 1743)
            let facet_req = parse(
                &eng,
                json!({
                    "q": "common",
                    "facets": ["page_url"],
                    "group_by": "page_url",
                    "limit": 5
                }),
            );
            crate::query::filter::reset_collector_high_water();
            let res = eng.search(&facet_req);
            if expect_ok {
                assert_eq!(res.unwrap().total_hits, 10, "{label} single_facet");
            } else {
                let err = res.unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{label} single_facet");
                assert!(is_search_too_large(&err), "{label} single_facet: {err}");
                let hw = crate::query::filter::collector_high_water();
                assert!(hw <= MOST_GROUP_CANDIDATES, "{label} single_facet buffered {hw} > {cap}");
            }

            // 1d. Flushed 2-term proximity OR (`search_l1_metas_scored` line 1403)
            let prox2_req = parse(
                &eng,
                json!({
                    "q": "paira pairb",
                    "default_operator": "or",
                    "enable_proximity_boost": true,
                    "group_by": "page_url",
                    "limit": 5
                }),
            );
            crate::query::filter::reset_collector_high_water();
            let res = eng.search(&prox2_req);
            if expect_ok {
                assert_eq!(res.unwrap().total_hits, 10, "{label} prox2");
            } else {
                let err = res.unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{label} prox2");
                assert!(is_search_too_large(&err), "{label} prox2: {err}");
                let hw = crate::query::filter::collector_high_water();
                assert!(hw <= MOST_GROUP_CANDIDATES, "{label} prox2 buffered {hw} > {cap}");
            }
        }

        // 2. Two-segment split: seg 0 matches `cap - 10` docs (leaving `remaining = 10` for seg 1).
        //    Verify seg 1 with 10 matches succeeds, while seg 1 with 11 or 5,000 matches overflows
        //    with seg 1's collector high-water strictly <= remaining (10) and SegmentScores unused
        //    on seg 1.
        for (label, seg1_count, expect_ok) in [
            ("two_seg_exact", 10u64, true),
            ("two_seg_plus_1", 11, false),
            ("two_seg_5000", 5_000, false),
        ] {
            let eng = TalonEngine::create_empty(&dir.join(label), schema_cap()).unwrap();
            seed_docs(&eng, 1, cap - 10);
            eng.flush_l0(1).unwrap();
            seed_docs(&eng, cap, seg1_count);
            eng.flush_l0(1).unwrap();
            assert_eq!(eng.snap.load().segments().len(), 2);

            let mut sorted_req =
                parse(&eng, json!({ "q": "common", "group_by": "page_url", "limit": 5 }));
            sorted_req.sort_by = crate::SortBy::IdAsc;
            crate::query::filter::reset_collector_high_water();
            let res = eng.search(&sorted_req);
            if expect_ok {
                assert_eq!(res.unwrap().total_hits, 10, "{label} sorted");
            } else {
                let err = res.unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{label} sorted");
                assert!(is_search_too_large(&err), "{label} sorted: {err}");
                assert!(crate::query::filter::collector_high_water() <= (cap - 10) as usize);
            }

            let wide_req = parse(
                &eng,
                json!({
                    "query": {
                        "kind": "terms",
                        "terms": wide_terms,
                        "require_all": false
                    },
                    "facets": ["page_url"],
                    "group_by": "page_url",
                    "limit": 5
                }),
            );
            crate::query::filter::reset_collector_high_water();
            let res = eng.search(&wide_req);
            if expect_ok {
                assert_eq!(res.unwrap().total_hits, 10, "{label} wide_or");
            } else {
                let err = res.unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{label} wide_or");
                assert!(is_search_too_large(&err), "{label} wide_or: {err}");
                assert!(crate::query::filter::collector_high_water() <= (cap - 10) as usize);
            }

            // Direct remaining-budget check on seg 1 alone (`remaining = 10` on a 5,000-doc seg):
            // proves neither `docs_with_any_capped` nor `search_or_exact` buffers > 10 entries.
            if seg1_count == 5_000 {
                let snap = eng.snap.load();
                let seg1 = &snap.segments()[1];
                let bp = <crate::packing::BitPacker4x as crate::packing::BitPacker>::new();
                let clock = crate::clock::Clock::new(None, None);
                let ticks = crate::clock::Ticks::new(&clock);
                let empty_ts = crate::segment::SegmentTombstones::default();
                let (tid, meta) = seg1.dict().lookup_term("common").unwrap();
                let sm = crate::query::cursor::ScoredMeta::local(tid, meta, seg1.meta.doc_count);

                crate::query::filter::reset_collector_high_water();
                let err = crate::query::filter::docs_with_any_capped(
                    seg1,
                    &seg1.postings,
                    bp,
                    &[sm],
                    None,
                    None,
                    &empty_ts,
                    10,
                    &ticks,
                )
                .unwrap_err();
                assert_eq!(err, 11);
                assert!(
                    crate::query::filter::collector_high_water() <= 10,
                    "seg1 docs_with_any_capped buffered {} > 10",
                    crate::query::filter::collector_high_water()
                );

                let wide_metas: Vec<_> = wide_terms
                    .iter()
                    .filter_map(|t| {
                        let (tid, m) = seg1.dict().lookup_term(t)?;
                        Some(crate::query::cursor::ScoredMeta::local(tid, m, seg1.meta.doc_count))
                    })
                    .collect();
                assert!(wide_metas.len() > 64);
                let mut facet_slot: Option<roaring::RoaringBitmap> = None;
                let mut facet_opt = Some(&mut facet_slot);
                crate::query::filter::reset_collector_high_water();
                crate::query::scorers::reset_segment_scores_high_water();
                let (docs, total) = crate::query::scorers::search_or_exact(
                    seg1,
                    bp,
                    &wide_metas,
                    crate::FieldMask::All,
                    None,
                    None,
                    &empty_ts,
                    11,
                    10,
                    true,
                    &ticks,
                    &mut facet_opt,
                );
                assert!(docs.is_empty());
                assert_eq!(total, 11);
                assert_eq!(
                    crate::query::scorers::segment_scores_high_water(),
                    0,
                    "seg1 wide_or with remaining=10 must not allocate SegmentScores for 5,000 docs"
                );
                assert!(
                    crate::query::filter::collector_high_water() <= 10,
                    "seg1 wide_or buffered {} > 10",
                    crate::query::filter::collector_high_water()
                );
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn grouped_wide_prefix_and_infix_and_bound_open_readers() {
        let dir = std::env::temp_dir().join(format!(
            "talon_group_wide_readers_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let wide_schema: IndexSchema = serde_json::from_value(json!({
            "fields": {
                "id": "id",
                "title": "title",
                "body": "text",
                "page_url": "filter",
                "brand": "filter",
                "priority": "number"
            }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir.join("a"), wide_schema.clone()).unwrap();
        // Segment has > `MOST_GROUP_CANDIDATES` total docs so `SegmentScores::if_smaller_capped`
        // declines whole-segment arrays, while 100 matching docs carry 80 distinct `pfx*` terms
        // and 40+40 distinct `ia*`/`ib*` infix-AND terms (> `GROUPED_READER_BATCH` = 16 and > 64).
        // All matching docs share `priority: 1` so `sort: ["priority"]` triggers relevance
        // tie-breaking, and ids 91..=100 have repeated title terms so they lead their groups.
        let filler_docs = (MOST_GROUP_CANDIDATES + 100) as u64;
        let matching_docs = 100u64;
        let mut docs = Vec::with_capacity((filler_docs + matching_docs) as usize);
        for i in 0..matching_docs {
            let pfx = format!("pfx{:02}", i % 80);
            let ia = format!("xzia{:02}q", i % 40);
            let ib = format!("wzib{:02}r", i % 40);
            let title = if i >= 90 { format!("{pfx} {pfx} {pfx} {ia}") } else { ia.clone() };
            let brand = if i % 2 == 0 { "x" } else { "y" };
            docs.push(json!({
                "id": i + 1,
                "page_url": format!("/grp/{}", i % 10),
                "brand": brand,
                "priority": 1,
                "title": title,
                "body": format!("{pfx} {ia} {ib}")
            }));
        }
        for i in 0..filler_docs {
            let id = matching_docs + i + 1;
            docs.push(json!({
                "id": id,
                "page_url": format!("/filler/{}", i % 10),
                "brand": "z",
                "priority": id,
                "title": "filler",
                "body": "filler"
            }));
        }
        let raw = serde_json::to_vec(&docs).unwrap();
        eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
        eng.flush_l0(1).unwrap();
        assert!(eng.snap.load().segments()[0].meta.doc_count as usize > MOST_GROUP_CANDIDATES);

        let parse = |body: Value| {
            serde_json::from_value::<SearchBody>(body)
                .unwrap()
                .into_search_request(eng.mapper())
                .unwrap()
        };
        let batch = crate::query::scorers::GROUPED_READER_BATCH;

        // 1. Grouped prefix (`search_or_exact` streaming path): 80 lists > batch.
        let pfx_req = parse(json!({
            "query": { "kind": "prefix", "prefix": "pfx", "prefer_exact": false },
            "group_by": { "field": "page_url", "limit": 2 },
            "limit": 20
        }));
        crate::query::scorers::reset_open_readers_high_water();
        crate::query::scorers::reset_segment_scores_high_water();
        let resp = eng.search(&pfx_req).unwrap();
        assert_eq!(resp.total_hits, 10);
        assert!(resp.groups.as_deref().unwrap().iter().all(|g| g.group_total == 10));
        assert_eq!(crate::query::scorers::segment_scores_high_water(), 0);
        assert!(
            crate::query::scorers::open_readers_high_water() <= batch,
            "prefix opened {} readers > batch {}",
            crate::query::scorers::open_readers_high_water(),
            batch
        );

        // 2. Grouped prefix with custom `field_weights` (`search_l1_terms_general` streaming path).
        let pfx_weighted = parse(json!({
            "query": { "kind": "prefix", "prefix": "pfx", "prefer_exact": false },
            "weights": { "title": 3.0, "body": 1.0 },
            "group_by": { "field": "page_url", "limit": 2 },
            "limit": 20
        }));
        crate::query::scorers::reset_open_readers_high_water();
        crate::query::scorers::reset_segment_scores_high_water();
        let resp = eng.search(&pfx_weighted).unwrap();
        assert_eq!(resp.total_hits, 10);
        assert!(resp.groups.as_deref().unwrap().iter().all(|g| g.group_total == 10));
        assert_eq!(crate::query::scorers::segment_scores_high_water(), 0);
        assert!(
            crate::query::scorers::open_readers_high_water() <= batch,
            "weighted prefix opened {} readers > batch {}",
            crate::query::scorers::open_readers_high_water(),
            batch
        );

        // 3. Grouped sorted prefix (`search_l1_terms_general` -> `docs_with_any_capped` streaming).
        let mut pfx_sorted = pfx_req.clone();
        pfx_sorted.sort_by = crate::SortBy::IdAsc;
        crate::query::scorers::reset_open_readers_high_water();
        let resp = eng.search(&pfx_sorted).unwrap();
        assert_eq!(resp.total_hits, 10);
        assert!(resp.groups.as_deref().unwrap().iter().all(|g| g.group_total == 10));
        assert!(
            crate::query::scorers::open_readers_high_water() <= batch,
            "sorted prefix opened {} readers > batch {}",
            crate::query::scorers::open_readers_high_water(),
            batch
        );

        // 4. Grouped infix-AND (`search_l1_groups_and` streaming path): 40 + 40 = 80 lists > batch.
        let infix_and_req = parse(json!({
            "query": {
                "kind": "infix_terms",
                "needles": ["ia", "ib"],
                "require_all": true
            },
            "group_by": { "field": "page_url", "limit": 2 },
            "limit": 20
        }));
        crate::query::scorers::reset_open_readers_high_water();
        crate::query::scorers::reset_segment_scores_high_water();
        let resp = eng.search(&infix_and_req).unwrap();
        assert_eq!(resp.total_hits, 10);
        assert!(resp.groups.as_deref().unwrap().iter().all(|g| g.group_total == 10));
        assert_eq!(crate::query::scorers::segment_scores_high_water(), 0);
        assert!(
            crate::query::scorers::open_readers_high_water() <= batch,
            "infix-AND opened {} readers > batch {}",
            crate::query::scorers::open_readers_high_water(),
            batch
        );

        // 5. Single-index tied `sort: ["priority"]` wide prefix (with `explain: true` so both
        //    tie-breaking and explanation rescoring exercise `rank_only_budgeted`).
        let tied_sort_req = parse(json!({
            "query": { "kind": "prefix", "prefix": "pfx", "prefer_exact": false },
            "sort": ["priority"],
            "explain": true,
            "group_by": { "field": "page_url", "limit": 2 },
            "limit": 20
        }));
        crate::query::scorers::reset_open_readers_high_water();
        crate::query::scorers::reset_segment_scores_high_water();
        let resp = eng.search(&tied_sort_req).unwrap();
        assert_eq!(resp.total_hits, 10);
        assert!(resp.groups.as_deref().unwrap().iter().all(|g| g.group_total == 10));
        // Repeated title matches (`id` 91..=100) must be promoted to lead each tied group.
        assert!(
            resp.hits.iter().all(|h| (91..=100).contains(&h.id)),
            "expected ids 91..=100 as leads, got {:?}",
            resp.hits.iter().map(|h| h.id).collect::<Vec<_>>()
        );
        assert_eq!(crate::query::scorers::segment_scores_high_water(), 0);
        assert!(
            crate::query::scorers::open_readers_high_water() <= batch,
            "single-index tied sorted prefix opened {} readers > batch {}",
            crate::query::scorers::open_readers_high_water(),
            batch
        );

        // 6. Multi-index tied `sort: ["priority"]` wide prefix (with `explain: true`): second
        //    index also carries > 64 `pfx*` terms and 40+40 `ia*`/`ib*` terms on a large segment
        //    and stronger title matches for `/grp/0..=9` so multi-index `by_relevance`
        //    tie-breaking promotes index `b` leads.
        let eng_b = TalonEngine::create_empty(&dir.join("b"), wide_schema).unwrap();
        let mut docs_b = Vec::with_capacity((filler_docs + 80) as usize);
        for i in 0..80u64 {
            let pfx = format!("pfx{i:02}");
            let ia = format!("xzia{:02}q", i % 40);
            let ib = format!("wzib{:02}r", i % 40);
            let title =
                if i < 10 { format!("{pfx} {pfx} {pfx} {pfx} {pfx} {pfx}") } else { String::new() };
            let brand = if i % 2 == 0 { "x" } else { "y" };
            docs_b.push(json!({
                "id": 50_000 + i + 1,
                "page_url": format!("/grp/{}", i % 10),
                "brand": brand,
                "priority": 1,
                "title": title,
                "body": format!("{pfx} {ia} {ib}")
            }));
        }
        for i in 0..filler_docs {
            let id = 60_000 + i + 1;
            docs_b.push(json!({
                "id": id,
                "page_url": format!("/filler_b/{}", i % 10),
                "brand": "z",
                "priority": id,
                "title": "filler",
                "body": "filler"
            }));
        }
        let raw_b = serde_json::to_vec(&docs_b).unwrap();
        eng_b.upsert(eng_b.mapper().parse_docs(&raw_b).unwrap()).unwrap();
        eng_b.flush_l0(1).unwrap();
        assert!(eng_b.snap.load().segments()[0].meta.doc_count as usize > MOST_GROUP_CANDIDATES);

        let multi = SeveralIndexes::new(vec![("a", &eng), ("b", &eng_b)]).unwrap();
        crate::query::scorers::reset_open_readers_high_water();
        crate::query::scorers::reset_segment_scores_high_water();
        let resp = multi.search(&tied_sort_req).unwrap();
        assert_eq!(resp.total_hits, 10);
        assert!(resp.groups.as_deref().unwrap().iter().all(|g| g.group_total == 18));
        // Index `b` ids 50_001..=50_010 have 6x title matches and must lead all 10 groups.
        assert!(
            resp.hits
                .iter()
                .all(|h| h.index.as_deref() == Some("b") && (50_001..=50_010).contains(&h.id)),
            "expected index b leads 50001..=50010, got {:?}",
            resp.hits.iter().map(|h| (&h.index, h.id)).collect::<Vec<_>>()
        );
        assert_eq!(crate::query::scorers::segment_scores_high_water(), 0);
        assert!(
            crate::query::scorers::open_readers_high_water() <= batch,
            "multi-index tied sorted prefix opened {} readers > batch {}",
            crate::query::scorers::open_readers_high_water(),
            batch
        );

        // 7. Disjunctive facets (`filter: { brand: "x" }, facets: ["brand"]`) on grouped wide
        //    prefix, weighted prefix, and infix-AND across BOTH single-index and multi-index:
        //    the facet-counting sibling pass must keep readers <= batch and `SegmentScores == 0`
        //    while returning exact disjunctive counts for both `"x"` and `"y"`.
        let brand_counts =
            |resp: &crate::SearchResponse| -> std::collections::BTreeMap<String, u64> {
                let counts = resp.counts.as_ref().expect("expected own facet counts");
                let field = counts.get("brand").expect("expected brand counts");
                field
                    .values
                    .as_deref()
                    .expect("expected value counts for brand")
                    .iter()
                    .map(|vc| (vc.value.as_str().unwrap().to_owned(), vc.count))
                    .collect()
            };
        let disj_cases = [
            (
                "prefix",
                parse(json!({
                    "query": { "kind": "prefix", "prefix": "pfx", "prefer_exact": false },
                    "filter": { "brand": "x" },
                    "facets": ["brand"],
                    "group_by": { "field": "page_url", "limit": 2 },
                    "limit": 20
                })),
            ),
            (
                "weighted_prefix",
                parse(json!({
                    "query": { "kind": "prefix", "prefix": "pfx", "prefer_exact": false },
                    "weights": { "title": 3.0, "body": 1.0 },
                    "filter": { "brand": "x" },
                    "facets": ["brand"],
                    "group_by": { "field": "page_url", "limit": 2 },
                    "limit": 20
                })),
            ),
            (
                "infix_and",
                parse(json!({
                    "query": {
                        "kind": "infix_terms",
                        "needles": ["ia", "ib"],
                        "require_all": true
                    },
                    "filter": { "brand": "x" },
                    "facets": ["brand"],
                    "group_by": { "field": "page_url", "limit": 2 },
                    "limit": 20
                })),
            ),
        ];
        for (label, req) in &disj_cases {
            // Single-index: 50 matching `"x"` docs across 5 even `/grp/{0,2,4,6,8}` groups
            // (10 docs per group); disjunctive facet counts must see all 50 `"x"` + 50 `"y"`.
            crate::query::scorers::reset_open_readers_high_water();
            crate::query::scorers::reset_segment_scores_high_water();
            let resp = eng.search(req).unwrap();
            assert_eq!(resp.total_hits, 5, "single {label} groups");
            assert!(
                resp.groups.as_deref().unwrap().iter().all(|g| g.group_total == 10),
                "single {label} group_totals: {:?}",
                resp.groups.as_deref().unwrap().iter().map(|g| g.group_total).collect::<Vec<_>>()
            );
            let bc = brand_counts(&resp);
            assert_eq!(bc.get("x"), Some(&50), "single {label} brand=x count");
            assert_eq!(bc.get("y"), Some(&50), "single {label} brand=y count");
            assert_eq!(
                crate::query::scorers::segment_scores_high_water(),
                0,
                "single {label} disjunctive facet sibling pass allocated SegmentScores"
            );
            assert!(
                crate::query::scorers::open_readers_high_water() <= batch,
                "single {label} disjunctive facet sibling pass opened {} readers > batch {}",
                crate::query::scorers::open_readers_high_water(),
                batch
            );

            // Multi-index: 50 + 40 = 90 `"x"` docs across 5 even `/grp/{0,2,4,6,8}` groups
            // (18 docs per group); disjunctive facet counts must see all 90 `"x"` + 90 `"y"`.
            crate::query::scorers::reset_open_readers_high_water();
            crate::query::scorers::reset_segment_scores_high_water();
            let resp = multi.search(req).unwrap();
            assert_eq!(resp.total_hits, 5, "multi {label} groups");
            assert!(
                resp.groups.as_deref().unwrap().iter().all(|g| g.group_total == 18),
                "multi {label} group_totals: {:?}",
                resp.groups.as_deref().unwrap().iter().map(|g| g.group_total).collect::<Vec<_>>()
            );
            let bc = brand_counts(&resp);
            assert_eq!(bc.get("x"), Some(&90), "multi {label} brand=x count");
            assert_eq!(bc.get("y"), Some(&90), "multi {label} brand=y count");
            assert_eq!(
                crate::query::scorers::segment_scores_high_water(),
                0,
                "multi {label} disjunctive facet sibling pass allocated SegmentScores"
            );
            assert!(
                crate::query::scorers::open_readers_high_water() <= batch,
                "multi {label} disjunctive facet sibling pass opened {} readers > batch {}",
                crate::query::scorers::open_readers_high_water(),
                batch
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn stored_doc_fallbacks_check_deadline_before_decoding() {
        let dir = std::env::temp_dir().join(format!(
            "talon_group_stored_doc_deadline_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let schema: IndexSchema = serde_json::from_value(json!({
            "fields": {
                "id": "id",
                "title": "title",
                "body": "text",
                "customer": "customer"
            }
        }))
        .unwrap();

        for (name, id_base) in [("a", 1u64), ("b", 10_001u64)] {
            let eng = TalonEngine::create_empty(&dir.join(name), schema.clone()).unwrap();
            let docs: Vec<Value> = (0..64u64)
                .map(|i| {
                    json!({
                        "id": id_base + i,
                        "customer": i + 1,
                        "title": "tied",
                        "body": "tied"
                    })
                })
                .collect();
            let raw = serde_json::to_vec(&docs).unwrap();
            eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
            eng.flush_l0(1).unwrap();
        }

        let eng_a = TalonEngine::open(&dir.join("a")).unwrap();

        // 1. Direct real-clock check: create `Ticks` while a short deadline is still live (so
        //    `ticks.left` is near `STEPS`), then wait past expiry. Both `customer_of_internal_id`
        //    and grouped `canonical_key_with(..., false, Some(&ticks))` must stop immediately with
        //    `TimedOut` BEFORE decoding a single stored doc (not waiting 1,024 ticks).
        {
            let snap = eng_a.snap.load();
            let seg = &snap.segments()[0];
            assert!(!seg.sort_runs_initialized());

            let deadline = crate::Deadline::after(5);
            let clock = crate::clock::Clock::new(None, Some(&deadline));
            let ticks = crate::clock::Ticks::new(&clock);
            std::thread::sleep(std::time::Duration::from_millis(12));

            crate::segment::reset_stored_doc_decodes();
            let err =
                crate::checked::whole(|| Ok(seg.customer_of_internal_id(0, &ticks))).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
            assert!(crate::clock::is_search_timeout(&err), "{err}");
            assert_eq!(
                crate::segment::stored_doc_decodes(),
                0,
                "customer_of_internal_id decoded a stored doc after deadline expired"
            );

            crate::segment::reset_stored_doc_decodes();
            let err = crate::checked::whole(|| Ok(seg.canonical_key_with(0, false, Some(&ticks))))
                .unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
            assert!(crate::clock::is_search_timeout(&err), "{err}");
            assert_eq!(
                crate::segment::stored_doc_decodes(),
                0,
                "grouped canonical_key_with decoded a stored doc after deadline expired"
            );

            // Once `sort_runs` is cached, both cached-run fast paths succeed without decoding
            // stored docs or paying a `ticks.look()` check.
            let _ = seg.roaring();
            let (expected_key, _) = seg.canonical_key_with(0, true, None);
            assert!(seg.sort_runs_initialized());
            crate::segment::reset_stored_doc_decodes();
            assert_eq!(seg.customer_of_internal_id(0, &ticks), 1);
            assert_eq!(seg.canonical_key_with(0, false, Some(&ticks)).0, expected_key);
            assert_eq!(crate::segment::stored_doc_decodes(), 0);
        }
        drop(eng_a);

        // 2. End-to-end deterministic deadline checks on freshly reopened cold segments:
        //    - Single-index customer grouping (`customer_of_internal_id` fallback)
        //    - Multi-index tied grouped search (`canonical_key_with` fallback)
        //    Both must propagate `TimedOut` cleanly instead of returning a partial/zeroed answer.
        let cold_a = TalonEngine::open(&dir.join("a")).unwrap();
        let cold_b = TalonEngine::open(&dir.join("b")).unwrap();
        let cold_multi = SeveralIndexes::new(vec![("a", &cold_a), ("b", &cold_b)]).unwrap();

        let base_req = serde_json::from_value::<SearchBody>(json!({
            "q": "tied",
            "group_by": "customer",
            "limit": 64
        }))
        .unwrap()
        .into_search_request(cold_a.mapper())
        .unwrap();

        // Measure total looks on a complete run, then stop partway through stored-doc fallbacks.
        let (count_dl, total_looks) = crate::Deadline::at_look(u64::MAX);
        let mut measure_req = base_req.clone();
        measure_req.deadline = Some(count_dl);
        let full = cold_a.search(&measure_req).unwrap();
        assert_eq!(full.total_hits, 64);
        let looks_single = total_looks.count.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            looks_single > 32,
            "expected per-doc looks during customer grouping, got {looks_single}"
        );

        let (cut_dl, _) = crate::Deadline::at_look(looks_single - 10);
        let mut cut_req = base_req.clone();
        cut_req.deadline = Some(cut_dl);
        crate::segment::reset_stored_doc_decodes();
        let err = cold_a.search(&cut_req).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(crate::clock::is_search_timeout(&err), "{err}");
        assert!(
            crate::segment::stored_doc_decodes() < 64,
            "customer grouping decoded all {} docs instead of stopping early",
            crate::segment::stored_doc_decodes()
        );

        // Multi-index tied canonical tie-break on cold segments.
        let (count_dl_m, total_looks_m) = crate::Deadline::at_look(u64::MAX);
        let mut measure_multi = base_req.clone();
        measure_multi.deadline = Some(count_dl_m);
        crate::segment::reset_stored_doc_decodes();
        let full_m = cold_multi.search(&measure_multi).unwrap();
        let full_decodes_m = crate::segment::stored_doc_decodes();
        assert_eq!(full_m.total_hits, 64);
        assert!(full_decodes_m >= 128, "expected stored-doc decodes, got {full_decodes_m}");
        let looks_multi = total_looks_m.count.load(std::sync::atomic::Ordering::Relaxed);
        assert!(looks_multi > 64, "expected per-doc looks during tied merge, got {looks_multi}");

        let (cut_dl_m, _) = crate::Deadline::at_look(looks_multi / 2);
        let mut cut_multi = base_req;
        cut_multi.deadline = Some(cut_dl_m);
        crate::segment::reset_stored_doc_decodes();
        let err = cold_multi.search(&cut_multi).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(crate::clock::is_search_timeout(&err), "{err}");
        assert!(
            crate::segment::stored_doc_decodes() < full_decodes_m,
            "tied canonical merge decoded {} / {} docs instead of stopping early",
            crate::segment::stored_doc_decodes(),
            full_decodes_m
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn warm_roaring_selective_grouped_ties_never_build_sort_runs() {
        let dir = std::env::temp_dir().join(format!(
            "talon_group_warm_no_sort_runs_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let schema: IndexSchema = serde_json::from_value(json!({
            "fields": {
                "id": "id",
                "title": "title",
                "body": "text",
                "customer": "customer"
            }
        }))
        .unwrap();

        // Two indexes, each with 600 distinct customers per segment; only 4 docs per index match
        // `"rare_tied"` (all with identical scores so multi-index `merge_best` invokes
        // `canonical_key_with`).
        for (name, id_base) in [("warm_a", 1u64), ("warm_b", 10_001u64)] {
            let eng = TalonEngine::create_empty(&dir.join(name), schema.clone()).unwrap();
            let docs: Vec<Value> = (0..600u64)
                .map(|i| {
                    let customer = if i < 4 { (i % 2) + 1 } else { 1_000 + i };
                    let text = if i < 4 { "rare_tied" } else { "filler" };
                    json!({
                        "id": id_base + i,
                        "customer": customer,
                        "title": text,
                        "body": text
                    })
                })
                .collect();
            let raw = serde_json::to_vec(&docs).unwrap();
            eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
            eng.flush_l0(1).unwrap();
        }

        let eng_a = TalonEngine::open(&dir.join("warm_a")).unwrap();
        let eng_b = TalonEngine::open(&dir.join("warm_b")).unwrap();
        let multi = SeveralIndexes::new(vec![("a", &eng_a), ("b", &eng_b)]).unwrap();

        // Pre-warm `roaring_lazy` on each index via a single-index customer-filtered search (which
        // loads `roaring.bin` without running multi-index tie-breaking or initializing `sort_runs`).
        let warmup = serde_json::from_value::<SearchBody>(json!({
            "q": "filler",
            "filter": { "customer": 1_010 },
            "limit": 5
        }))
        .unwrap()
        .into_search_request(eng_a.mapper())
        .unwrap();
        assert_eq!(eng_a.search(&warmup).unwrap().total_hits, 1);
        assert_eq!(eng_b.search(&warmup).unwrap().total_hits, 1);
        for eng in [&eng_a, &eng_b] {
            for seg in eng.snap.load().segments() {
                assert!(seg.roaring_if_loaded().is_some(), "roaring_lazy should be warm");
                assert!(!seg.sort_runs_initialized(), "sort_runs must start uninitialized");
            }
        }

        // Tied selective grouped search across the pre-warmed indexes: must return exact canonical
        // tie order AND leave `sort_runs` uninitialized (`None`) on every segment.
        let req = serde_json::from_value::<SearchBody>(json!({
            "q": "rare_tied",
            "group_by": { "field": "customer", "limit": 4 },
            "limit": 10
        }))
        .unwrap()
        .into_search_request(eng_a.mapper())
        .unwrap();
        let resp = multi.search(&req).unwrap();
        assert_eq!(resp.total_hits, 2);
        let groups = resp.groups.as_deref().unwrap();
        assert_eq!(groups.len(), 2);
        // Customer 1 ranks ahead of customer 2 by canonical key `(tenant, place, ext_id)`;
        // within customer 1, id 1 (idx a) < id 3 (idx a) < id 10001 (idx b) < id 10003 (idx b).
        assert_eq!(resp.hits[0].index.as_deref(), Some("a"));
        assert_eq!(resp.hits[0].id, 1);
        assert_eq!(groups[0].group_total, 4);
        assert_eq!(
            groups[0].group_hits.iter().map(|h| (h.index.as_deref(), h.id)).collect::<Vec<_>>(),
            vec![(Some("a"), 3), (Some("b"), 10_001), (Some("b"), 10_003)]
        );
        assert_eq!(resp.hits[1].index.as_deref(), Some("a"));
        assert_eq!(resp.hits[1].id, 2);
        assert_eq!(groups[1].group_total, 4);
        assert_eq!(
            groups[1].group_hits.iter().map(|h| (h.index.as_deref(), h.id)).collect::<Vec<_>>(),
            vec![(Some("a"), 4), (Some("b"), 10_002), (Some("b"), 10_004)]
        );
        for eng in [&eng_a, &eng_b] {
            for seg in eng.snap.load().segments() {
                assert!(
                    !seg.sort_runs_initialized(),
                    "selective grouped tie on warm roaring must not build SortRuns"
                );
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn cold_grouped_tied_ranks_never_decode_roaring() {
        let dir = std::env::temp_dir().join(format!(
            "talon_group_cold_ties_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let schema: IndexSchema = serde_json::from_value(json!({
            "fields": {
                "id": "id",
                "title": "title",
                "body": "text",
                "customer": "customer",
                "page_url": "filter"
            }
        }))
        .unwrap();

        // Two indexes, each with 400 identically-scoring docs across 200 distinct customers (> 256
        // `KEYS_UNPACKED` threshold so unguarded `canonical_key` would call `read_roaring`).
        for (name, id_base) in [("idx_a", 1u64), ("idx_b", 10_001u64)] {
            let eng = TalonEngine::create_empty(&dir.join(name), schema.clone()).unwrap();
            let docs: Vec<Value> = (0..400u64)
                .map(|i| {
                    json!({
                        "id": id_base + i,
                        "customer": (i % 200) + 1,
                        "page_url": format!("/p/{}", i % 200),
                        "title": "tied",
                        "body": "tied"
                    })
                })
                .collect();
            let raw = serde_json::to_vec(&docs).unwrap();
            eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
            eng.flush_l0(1).unwrap();
        }

        // Single index with 2 flushed segments (350 docs each = 700 tied docs across 175 customers)
        // to exercise single-index `order_equal` > 256 ties too.
        {
            let eng = TalonEngine::create_empty(&dir.join("single_2seg"), schema).unwrap();
            for seg in 0..2u64 {
                let docs: Vec<Value> = (0..350u64)
                    .map(|i| {
                        json!({
                            "id": seg * 1_000 + i + 1,
                            "customer": (i % 175) + 1,
                            "page_url": format!("/p/{}", i % 175),
                            "title": "tied",
                            "body": "tied"
                        })
                    })
                    .collect();
                let raw = serde_json::to_vec(&docs).unwrap();
                eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
                eng.flush_l0(1).unwrap();
            }
        }

        let cold_a = TalonEngine::open(&dir.join("idx_a")).unwrap();
        let cold_b = TalonEngine::open(&dir.join("idx_b")).unwrap();
        let cold_multi = SeveralIndexes::new(vec![("a", &cold_a), ("b", &cold_b)]).unwrap();
        let cold_single = TalonEngine::open(&dir.join("single_2seg")).unwrap();

        let own_req = serde_json::from_value::<SearchBody>(json!({
            "q": "tied",
            "group_by": { "field": "page_url", "limit": 2 },
            "limit": 200
        }))
        .unwrap()
        .into_search_request(cold_a.mapper())
        .unwrap();

        // 1. Cold tied grouped search on an own field (> 256 canonical_key calls): tie-breaking
        //    itself must perform zero roaring decodes and leave both `roaring_lazy` and
        //    `sort_runs` uninitialized.
        crate::segment::reset_roaring_decodes();
        let own_multi_resp = cold_multi.search(&own_req).unwrap();
        assert_eq!(
            crate::segment::roaring_decodes(),
            0,
            "cold multi-index grouped tie-break must not decode roaring.bin"
        );
        for eng in [&cold_a, &cold_b] {
            for seg in eng.snap.load().segments() {
                assert_eq!(seg.roaring_decodes(), 0);
                assert!(seg.roaring_if_loaded().is_none());
                assert!(!seg.sort_runs_initialized());
            }
        }
        assert_eq!(own_multi_resp.total_hits, 200);

        crate::segment::reset_roaring_decodes();
        let own_single_resp = cold_single.search(&own_req).unwrap();
        assert_eq!(
            crate::segment::roaring_decodes(),
            0,
            "cold single-index multi-segment grouped tie-break must not decode roaring.bin"
        );
        for seg in cold_single.snap.load().segments() {
            assert_eq!(seg.roaring_decodes(), 0);
            assert!(seg.roaring_if_loaded().is_none());
            assert!(!seg.sort_runs_initialized());
        }
        assert_eq!(own_single_resp.total_hits, 175);

        let req = serde_json::from_value::<SearchBody>(json!({
            "q": "tied",
            "group_by": { "field": "customer", "limit": 2 },
            "limit": 200
        }))
        .unwrap()
        .into_search_request(cold_a.mapper())
        .unwrap();

        // 2. Cold multi-index customer-grouped search with 800 tied hits (> 256 canonical_key
        //    calls): promotes `CustomerLookup` with 1 tenant-runs decode per segment while keeping
        //    `roaring_lazy` and `sort_runs` uninitialized.
        crate::segment::reset_roaring_decodes();
        let multi_cold_resp = cold_multi.search(&req).unwrap();
        assert_eq!(
            crate::segment::roaring_decodes(),
            2,
            "expected one tenant-runs decode per cold segment"
        );
        for eng in [&cold_a, &cold_b] {
            for seg in eng.snap.load().segments() {
                assert_eq!(seg.roaring_decodes(), 1);
                assert!(seg.roaring_if_loaded().is_none());
                assert!(!seg.sort_runs_initialized());
            }
        }
        assert_eq!(multi_cold_resp.total_hits, 200);
        assert!(multi_cold_resp.groups.as_deref().unwrap().iter().all(|g| g.group_total == 4));

        // 3. Cold single-index 2-segment customer-grouped search with 700 tied hits (> 256 ties).
        crate::segment::reset_roaring_decodes();
        let single_cold_resp = cold_single.search(&req).unwrap();
        assert_eq!(
            crate::segment::roaring_decodes(),
            2,
            "expected one tenant-runs decode per cold segment"
        );
        for seg in cold_single.snap.load().segments() {
            assert_eq!(seg.roaring_decodes(), 1);
            assert!(seg.roaring_if_loaded().is_none());
            assert!(!seg.sort_runs_initialized());
        }
        assert_eq!(single_cold_resp.total_hits, 175);
        assert!(single_cold_resp.groups.as_deref().unwrap().iter().all(|g| g.group_total == 4));

        // 4. Warm the exact same indexes (`roaring()` loaded) and confirm identical rank order
        //    and group totals!
        for eng in [&cold_a, &cold_b, &cold_single] {
            for seg in eng.snap.load().segments() {
                let _ = seg.roaring();
            }
        }
        let multi_warm_resp = cold_multi.search(&req).unwrap();
        let single_warm_resp = cold_single.search(&req).unwrap();
        let summary = |r: &crate::SearchResponse| {
            r.hits
                .iter()
                .zip(r.groups.as_deref().unwrap())
                .map(|(h, g)| {
                    (
                        h.index.clone(),
                        h.id,
                        g.group_total,
                        g.group_hits.iter().map(|s| (s.index.clone(), s.id)).collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(summary(&multi_cold_resp), summary(&multi_warm_resp));
        assert_eq!(summary(&single_cold_resp), summary(&single_warm_resp));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn cold_customer_grouping_promotes_without_loading_roaring_and_handles_fallbacks() {
        let dir = std::env::temp_dir().join(format!(
            "talon_group_cold_promo_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let schema: IndexSchema = serde_json::from_value(json!({
            "fields": {
                "id": "id",
                "title": "title",
                "body": "text",
                "customer": "customer"
            }
        }))
        .unwrap();
        let parse = |e: &TalonEngine, body: Value| {
            serde_json::from_value::<SearchBody>(body)
                .unwrap()
                .into_search_request(e.mapper())
                .unwrap()
        };

        // 1. Cold reopened 2,000-doc high-cardinality segment (500 customers x 4 docs each,
        //    including a large doc that forces a `OneByOne` docstore block): matches all 2,000
        //    docs with 1 roaring decode, <= 31 + limit stored-doc decodes, exact results, and
        //    leaves `roaring_lazy` uninitialized.
        let dense_dir = dir.join("dense_2k");
        {
            let eng = TalonEngine::create_empty(&dense_dir, schema.clone()).unwrap();
            let big_body = format!("dense2k {}", "largepayload ".repeat(2_000));
            let docs: Vec<Value> = (0..2_000u64)
                .map(|i| {
                    let body = if i == 7 { big_body.as_str() } else { "dense2k regular text" };
                    json!({
                        "id": i + 1,
                        "customer": (i % 500) + 1,
                        "title": format!("doc {i}"),
                        "body": body
                    })
                })
                .collect();
            let raw = serde_json::to_vec(&docs).unwrap();
            eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
            eng.flush_l0(1).unwrap();
        }
        let cold_dense = TalonEngine::open(&dense_dir).unwrap();
        {
            // Verify `customer_by_internal_id` matches `get_doc_by_internal_id().tenant_id` across
            // every doc (both normal multi-doc blocks and `OneByOne` blocks).
            let snap = cold_dense.snap.load();
            let seg = &snap.segments()[0];
            for d in 0..seg.meta.doc_count {
                assert_eq!(
                    seg.customer_by_internal_id(d).unwrap(),
                    seg.get_doc_by_internal_id(d).unwrap().tenant_id,
                    "internal_doc={d}"
                );
            }
            assert!(seg.roaring_if_loaded().is_none());

            // Verify expired deadline stops `decode_tenant_runs` BEFORE decoding `roaring.bin`.
            let deadline = crate::Deadline::after(5);
            let clock = crate::clock::Clock::new(None, Some(&deadline));
            let ticks = crate::clock::Ticks::new(&clock);
            std::thread::sleep(std::time::Duration::from_millis(12));
            let mut rem = super::MAX_CUSTOMER_RUNS;
            crate::segment::reset_roaring_decodes();
            let err =
                crate::checked::whole(|| Ok(seg.decode_tenant_runs(&mut rem, &ticks))).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
            assert!(crate::clock::is_search_timeout(&err), "{err}");
            assert_eq!(crate::segment::roaring_decodes(), 0);
            assert_eq!(rem, super::MAX_CUSTOMER_RUNS);
            assert!(seg.roaring_if_loaded().is_none());
        }

        let req_2k = parse(
            &cold_dense,
            json!({
                "q": "dense2k",
                "group_by": { "field": "customer", "limit": 2 },
                "limit": 10
            }),
        );
        crate::segment::reset_roaring_decodes();
        crate::segment::reset_stored_doc_decodes();
        let cold_resp = cold_dense.search(&req_2k).unwrap();
        let cold_doc_decodes = crate::segment::stored_doc_decodes();
        assert_eq!(cold_resp.total_hits, 500);
        assert!(cold_resp.groups.as_deref().unwrap().iter().all(|g| g.group_total == 4));
        assert_eq!(crate::segment::roaring_decodes(), 1);
        assert_eq!(super::LAST_CUSTOMER_RUNS.get(), 500);
        assert!(
            cold_doc_decodes <= 31 + 20,
            "expected <= 51 stored-doc decodes (31 sparse + page hydration), got {cold_doc_decodes}"
        );
        for seg in cold_dense.snap.load().segments() {
            assert!(seg.roaring_if_loaded().is_none());
            assert!(!seg.sort_runs_initialized());
        }
        // Warm segment and confirm identical grouped results.
        for seg in cold_dense.snap.load().segments() {
            let _ = seg.roaring();
        }
        let warm_resp = cold_dense.search(&req_2k).unwrap();
        assert_eq!(cold_resp.total_hits, warm_resp.total_hits);
        assert_eq!(
            cold_resp.hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            warm_resp.hits.iter().map(|h| h.id).collect::<Vec<_>>()
        );

        // 2. Over-budget cold segment (`MAX_CUSTOMER_RUNS + 100` distinct customers): falls back
        //    cleanly to `CustomerLookup::Direct` with exact results and `roaring_lazy` unloaded.
        let over_dir = dir.join("over_budget");
        let over_customers = (super::MAX_CUSTOMER_RUNS + 100) as u64;
        {
            let eng = TalonEngine::create_empty(&over_dir, schema.clone()).unwrap();
            let docs: Vec<Value> = (0..over_customers * 2)
                .map(|i| {
                    json!({
                        "id": i + 1,
                        "customer": (i % over_customers) + 1,
                        "title": "overcap",
                        "body": "overcap"
                    })
                })
                .collect();
            let raw = serde_json::to_vec(&docs).unwrap();
            eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
            eng.flush_l0(1).unwrap();
        }
        let cold_over = TalonEngine::open(&over_dir).unwrap();
        let req_over = parse(
            &cold_over,
            json!({
                "q": "overcap",
                "group_by": { "field": "customer", "limit": 2 },
                "limit": 10
            }),
        );
        let over_resp = cold_over.search(&req_over).unwrap();
        assert_eq!(over_resp.total_hits, over_customers);
        assert!(over_resp.groups.as_deref().unwrap().iter().all(|g| g.group_total == 2));
        assert_eq!(super::LAST_CUSTOMER_RUNS.get(), 0);
        assert!(cold_over.snap.load().segments().iter().all(|s| s.roaring_if_loaded().is_none()));

        // 3. Corrupted `roaring.bin` on a cold segment (>= 32 hits): `decode_tenant_runs` rejects
        //    integrity failure cleanly and falls back to `Direct` (`stored::customer`).
        let corrupt_dir = dir.join("corrupt_roaring");
        {
            let eng = TalonEngine::create_empty(&corrupt_dir, schema.clone()).unwrap();
            let docs: Vec<Value> = (0..100u64)
                .map(|i| {
                    json!({
                        "id": i + 1,
                        "customer": (i % 25) + 1,
                        "title": "corruptok",
                        "body": "corruptok"
                    })
                })
                .collect();
            let raw = serde_json::to_vec(&docs).unwrap();
            eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
            eng.flush_l0(1).unwrap();
        }
        let seg_dir = std::fs::read_dir(&corrupt_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| p.join("roaring.bin").is_file())
            .expect("segment dir with roaring.bin");
        std::fs::write(seg_dir.join("roaring.bin"), b"corrupted").unwrap();

        let cold_corrupt = TalonEngine::open(&corrupt_dir).unwrap();
        let req_corrupt = parse(
            &cold_corrupt,
            json!({
                "q": "corruptok",
                "group_by": { "field": "customer", "limit": 2 },
                "limit": 30
            }),
        );
        let corrupt_resp = cold_corrupt.search(&req_corrupt).unwrap();
        assert_eq!(corrupt_resp.total_hits, 25);
        assert!(corrupt_resp.groups.as_deref().unwrap().iter().all(|g| g.group_total == 4));
        assert_eq!(super::LAST_CUSTOMER_RUNS.get(), 0);
        assert!(cold_corrupt
            .snap
            .load()
            .segments()
            .iter()
            .all(|s| s.roaring_if_loaded().is_none()));

        // 4. Single-customer cold segment (>= 32 hits): promotes to `CustomerLookup::One` with 0
        //    retained runs and `roaring_lazy` unloaded.
        let one_dir = dir.join("single_customer");
        {
            let eng = TalonEngine::create_empty(&one_dir, schema).unwrap();
            let docs: Vec<Value> = (0..80u64)
                .map(|i| {
                    json!({
                        "id": i + 1,
                        "customer": 77,
                        "title": "onlyone",
                        "body": "onlyone"
                    })
                })
                .collect();
            let raw = serde_json::to_vec(&docs).unwrap();
            eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
            eng.flush_l0(1).unwrap();
        }
        let cold_one = TalonEngine::open(&one_dir).unwrap();
        let req_one = parse(
            &cold_one,
            json!({
                "q": "onlyone",
                "group_by": { "field": "customer", "limit": 3 },
                "limit": 10
            }),
        );
        crate::segment::reset_roaring_decodes();
        let one_resp = cold_one.search(&req_one).unwrap();
        assert_eq!(one_resp.total_hits, 1);
        assert_eq!(one_resp.groups.as_deref().unwrap()[0].group_total, 80);
        assert_eq!(crate::segment::roaring_decodes(), 1);
        assert_eq!(super::LAST_CUSTOMER_RUNS.get(), 0);
        assert!(cold_one.snap.load().segments().iter().all(|s| s.roaring_if_loaded().is_none()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn match_all_filtered_and_tombstoned_range_bound_temp_bitmap() {
        let dir = std::env::temp_dir().join(format!(
            "talon_group_match_all_bm_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let schema: IndexSchema = serde_json::from_value(json!({
            "fields": {
                "id": "id",
                "title": "title",
                "body": "text",
                "customer": "customer",
                "page_url": "filter"
            }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        // 1,200 docs in one flushed segment:
        // - customer 7 has 600 docs (contiguous range), of which 500 will be deleted (100 live).
        // - customer 8 has 600 docs (contiguous range), all live.
        // - `page_url == "/scatter"` alternates across customer 7 (even indices -> 300) and
        //   customer 8 (odd indices -> 300), so it is a scattered non-contiguous filter bitmap of
        //   600 docs.
        let docs: Vec<Value> = (0..1_200u64)
            .map(|i| {
                let customer = if i < 600 { 7 } else { 8 };
                let page_url = if i % 2 == 0 { "/scatter" } else { "/other" };
                json!({
                    "id": i + 1,
                    "customer": customer,
                    "page_url": page_url,
                    "title": "doc",
                    "body": "doc"
                })
            })
            .collect();
        let raw = serde_json::to_vec(&docs).unwrap();
        eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
        eng.flush_l0(1).unwrap();

        let snap = eng.snap.load();
        let seg = &snap.segments()[0];
        let clock = crate::clock::Clock::new(None, None);
        let ticks = crate::clock::Ticks::new(&clock);
        let empty_ts = crate::segment::SegmentTombstones::default();

        // Build a scattered bitmap of 600 non-contiguous internal doc IDs (all even internal IDs).
        let scatter_bm: roaring::RoaringBitmap = (0..1_200u32).step_by(2).collect();
        assert_eq!(scatter_bm.len(), 600);

        // 1. Scattered filter with 0 tombstones (600 live): below (599), at (600), above (601).
        for (budget, expect_ok, max_temp) in
            [(599u64, false, 0usize), (600, true, 600), (601, true, 600)]
        {
            let mut slot = None;
            crate::query::filter::reset_collector_high_water();
            let (hits, total) = crate::query::scorers::search_l1_match_all(
                seg,
                crate::SortBy::IdAsc,
                Some(&scatter_bm),
                None,
                &empty_ts,
                10,
                budget,
                Some(&mut slot),
                &ticks,
            );
            assert_eq!(total, 600, "clean scatter budget={budget}");
            if expect_ok {
                assert_eq!(hits.len(), 10, "clean scatter budget={budget}");
                assert_eq!(slot.as_ref().unwrap().len(), 600);
            } else {
                assert!(hits.is_empty(), "clean scatter budget={budget}");
                assert!(slot.is_none());
            }
            assert!(
                crate::query::filter::collector_high_water() <= max_temp,
                "clean scatter budget={budget}: temp bitmap {} > {max_temp}",
                crate::query::filter::collector_high_water()
            );
        }

        // 2. Heavily tombstoned scattered filter (600 in `bm`, 500 tombstoned -> 100 live):
        //    budgets 99 (below), 100 (at), 101 (above) must NEVER materialize all 600 IDs.
        let dead_scatter: Vec<u32> = (0..1_000u32).step_by(2).collect();
        assert_eq!(dead_scatter.len(), 500);
        let scatter_ts = empty_ts.with_added(&dead_scatter).unwrap();
        for (budget, expect_ok, expected_total, max_temp) in
            [(99u64, false, 100u64, 99usize), (100, true, 100, 100), (101, true, 100, 100)]
        {
            let mut slot = None;
            crate::query::filter::reset_collector_high_water();
            let (hits, total) = crate::query::scorers::search_l1_match_all(
                seg,
                crate::SortBy::IdAsc,
                Some(&scatter_bm),
                None,
                &scatter_ts,
                10,
                budget,
                Some(&mut slot),
                &ticks,
            );
            assert_eq!(total, expected_total, "tombstoned scatter budget={budget}");
            if expect_ok {
                assert_eq!(hits.len(), 10, "tombstoned scatter budget={budget}");
                assert_eq!(slot.as_ref().unwrap().len(), 100);
            } else {
                assert!(hits.is_empty(), "tombstoned scatter budget={budget}");
                assert!(slot.is_none());
            }
            assert!(
                crate::query::filter::collector_high_water() <= max_temp,
                "tombstoned scatter budget={budget}: temp bitmap {} > {max_temp}",
                crate::query::filter::collector_high_water()
            );
        }

        // 3. Heavily tombstoned contiguous range (0..=599 = 600 docs, 500 tombstoned -> 100 live):
        //    budgets 99 (below), 100 (at), 101 (above) must NEVER call `doc_range(0..600)`.
        let dead_range: Vec<u32> = (0..500u32).collect();
        let range_ts = empty_ts.with_added(&dead_range).unwrap();
        for (budget, expect_ok, expected_total, max_temp) in
            [(99u64, false, 100u64, 0usize), (100, true, 100, 100), (101, true, 100, 100)]
        {
            let mut slot = None;
            crate::query::filter::reset_collector_high_water();
            let (hits, total) = crate::query::scorers::search_l1_match_all(
                seg,
                crate::SortBy::IdAsc,
                None,
                Some((0, 599)),
                &range_ts,
                10,
                budget,
                Some(&mut slot),
                &ticks,
            );
            assert_eq!(total, expected_total, "tombstoned range budget={budget}");
            if expect_ok {
                assert_eq!(hits.len(), 10, "tombstoned range budget={budget}");
                assert_eq!(slot.as_ref().unwrap().len(), 100);
                assert!(slot.as_ref().unwrap().iter().eq(500..600));
            } else {
                assert!(hits.is_empty(), "tombstoned range budget={budget}");
                assert!(slot.is_none());
            }
            assert!(
                crate::query::filter::collector_high_water() <= max_temp,
                "tombstoned range budget={budget}: temp bitmap {} > {max_temp}",
                crate::query::filter::collector_high_water()
            );
        }

        // 4. End-to-end grouped `match_all` with tombstoned customer range & facets confirms
        //    exact group counts and bounded temp bitmap (100 live out of 600 range docs).
        drop(snap);
        for id in 1..=500u64 {
            eng.delete_live(id).unwrap();
        }
        let req = serde_json::from_value::<SearchBody>(json!({
            "query": { "kind": "match_all" },
            "filter": { "customer": 7 },
            "facets": ["page_url"],
            "group_by": "page_url",
            "limit": 10
        }))
        .unwrap()
        .into_search_request(eng.mapper())
        .unwrap();
        crate::query::filter::reset_collector_high_water();
        let resp = eng.search(&req).unwrap();
        assert_eq!(resp.total_hits, 2);
        let total_grouped: u64 =
            resp.groups.as_deref().unwrap().iter().map(|g| g.group_total).sum();
        assert_eq!(total_grouped, 100);
        assert!(
            crate::query::filter::collector_high_water() <= 100,
            "end-to-end tombstoned range match_all temp bitmap {} > 100",
            crate::query::filter::collector_high_water()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! Several indexes that are searched as one.

#[cfg(test)]
mod tests;

use crate::checked::whole;
use crate::clock::Clock;
use crate::doc::{CompleteRequest, Completions, SearchRequest, SearchResponse, MAX_COMPLETIONS};
use crate::mapping::DocMapper;
use crate::own::After;
use crate::query::{complete, execute_spelled, Part};
use crate::schema::IndexSchema;
use crate::{invalid_input, EngineSnapshot, TalonEngine};
use std::borrow::Cow;
use std::io;
use std::sync::Arc;

/// The most indexes in one search.
pub const MAX_INDEXES: usize = 64;

/// Indexes with the same settings that are searched together, each under a name.
///
/// A search finds what one index with all their documents finds. Ordinary searches capture one
/// published state across the indexes in this process (see `now`). Searches with
/// `include_private` capture each index in turn, and with documents, each index as one finished
/// write left it (see `pairs`). How rare a word is, which words a
/// prefix, a part or a typo stands for, and how a word is corrected or completed is decided by all of
/// them together. An ID that two of them have counts as two documents.
///
/// Indexes with and without the setting `typed_words_first` can be searched together when the search turns it off.
/// Their scores do not compare otherwise.
#[derive(Debug)]
pub struct SeveralIndexes<'a> {
    names: Vec<&'a str>,
    engines: Vec<&'a TalonEngine>,
    /// The first one that has another `typed_words_first` than the first of all.
    differs: Option<usize>,
}

impl<'a> SeveralIndexes<'a> {
    /// Fails without an index, for one that is named twice, and for ones with different settings.
    pub fn new(indexes: Vec<(&'a str, &'a TalonEngine)>) -> Result<Self, String> {
        Self::check_count(indexes.len())?;
        let (names, engines): (Vec<_>, Vec<_>) = indexes.into_iter().unzip();
        let mut differs = None;
        for (i, name) in names.iter().enumerate() {
            if names[..i].contains(name) {
                return Err(format!("index '{name}' is named twice"));
            }
            match engines[0].schema().differs_in(engines[i].schema()) {
                None => {}
                // The last one that is compared, so nothing else differs.
                Some("typed_words_first") => differs = differs.or(Some(i)),
                Some(setting) => {
                    return Err(format!(
                        "indexes '{}' and '{name}' cannot be searched together: their `{setting}` differs",
                        names[0]
                    ));
                }
            }
        }
        Ok(Self { names, engines, differs })
    }

    /// Refuses a number of indexes that no search takes.
    pub fn check_count(count: usize) -> Result<(), String> {
        if (1..=MAX_INDEXES).contains(&count) {
            return Ok(());
        }
        Err(format!("a search takes 1 to {MAX_INDEXES} indexes; this one names {count}"))
    }

    /// Reads searches and writes answers for all of them.
    pub fn mapper(&self) -> &Arc<DocMapper> {
        self.engines[0].mapper()
    }

    fn schema(&self) -> &IndexSchema {
        self.engines[0].schema()
    }

    fn pin(engine: &crate::EngineCore) -> Arc<EngineSnapshot> {
        let snapshot = engine.snap.load_full();
        engine.crash_point("after pinning an index", Some(&snapshot));
        snapshot
    }

    /// What each index has now, plus the companion full-view schema when `include_private` is active.
    ///
    /// With `include_private`, pin each companion in turn, or each primary if there are
    /// no private fields. A search that also gives documents uses `pairs`.
    ///
    /// Without it, capture is optimistic and never waits for a writer: refresh every reader
    /// once, load every snapshot, load them all again, and accept the first set only if every
    /// `Arc` is identical. The first set stays alive during validation, so its addresses cannot
    /// be reused, and every publish stores a freshly allocated snapshot — an identical `Arc`
    /// therefore means nothing published to that index between its two loads. The moment of the
    /// last first-pass load then had every first-pass snapshot published at once, which is the
    /// state the search runs on. Retries are bounded by `clock`, whose time starts here, before
    /// any refresh or load, and the same clock is shared with execution.
    ///
    /// This is one published state for handles in this process. A move made of two separate
    /// writes can still be observed between them — in neither index, or in both if inserted
    /// first — because those are published states too. Handles in other processes publish
    /// independently and are not captured at one moment.
    fn now(
        &self,
        include_private: bool,
        clock: &Clock,
    ) -> io::Result<(Vec<Arc<EngineSnapshot>>, Option<IndexSchema>)> {
        if include_private {
            return self.plain(self.schema().fields.has_private());
        }
        // One named index is already a whole collection at one moment: keep the
        // pre-capture behavior (refresh, pin once, no validation or clock) instead of
        // spending the request's search budget on capture retries.
        if self.engines.len() == 1 {
            return self.plain(false);
        }
        crate::clock::Ticks::new(clock).look();
        for &engine in &self.engines {
            engine.maybe_refresh_reader()?;
        }
        loop {
            crate::clock::Ticks::new(clock).look();
            let first: Vec<Arc<EngineSnapshot>> =
                self.engines.iter().map(|e| Self::pin(e)).collect();
            // The second pass compares on the fly and keeps no snapshots of its own.
            let same =
                self.engines.iter().zip(&first).all(|(e, a)| Arc::ptr_eq(a, &e.snap.load_full()));
            if same {
                return Ok((first, None));
            }
            #[cfg(not(target_family = "wasm"))]
            std::thread::yield_now();
        }
    }

    /// Per-index capture in list order: refresh then pin each index in turn, with no validation
    /// and no retries.
    fn plain(
        &self,
        include_private: bool,
    ) -> io::Result<(Vec<Arc<EngineSnapshot>>, Option<IndexSchema>)> {
        let mut snaps = Vec::with_capacity(self.engines.len());
        let mut priv_schema = None;
        for &engine in &self.engines {
            let priv_eng = if include_private { engine.private_engine()? } else { None };
            let target: &crate::EngineCore = priv_eng.as_deref().map_or(engine, |p| p);
            target.maybe_refresh_reader()?;
            if include_private && priv_schema.is_none() {
                priv_schema = Some(target.schema().clone());
            }
            snaps.push(Self::pin(target));
        }
        Ok((snaps, priv_schema))
    }

    /// The companion of each index, what is in it, and the primary with the documents of its hits, from
    /// one finished write of that index as for [`crate::EngineCore::search`]. Fails when an index gives
    /// no such pair in a few tries, and when the time of `clock` is up.
    #[expect(clippy::type_complexity, reason = "it is taken apart where it is made")]
    fn pairs(
        &self,
        clock: &Clock,
    ) -> io::Result<(Vec<Arc<EngineSnapshot>>, Vec<Arc<EngineSnapshot>>, IndexSchema)> {
        let ticks = crate::clock::Ticks::new(clock);
        let mut schema = None;
        let pair = |engine: &&TalonEngine| {
            // The time starts before a companion is looked up, as that can open it again.
            ticks.look();
            let Some(companion) = engine.private_engine()? else {
                engine.maybe_refresh_reader()?;
                let primary = Self::pin(engine);
                return Ok((Arc::clone(&primary), primary));
            };
            schema.get_or_insert_with(|| companion.schema().clone());
            engine.pin_private_pair(&companion, clock)
        };
        let pairs = self.engines.iter().map(pair).collect::<io::Result<Vec<_>>>()?;
        let (private, primary) = pairs.into_iter().unzip();
        Ok((private, primary, schema.unwrap_or_else(|| self.schema().clone())))
    }

    /// Like [`crate::EngineCore::search`]. Each hit names its index. Equal scores come in the order of a single
    /// index, and what is still equal in the order of the indexes.
    pub fn search(&self, req: &SearchRequest) -> io::Result<SearchResponse> {
        self.schema().check_customer_filter(&req.filter)?;
        if let Some(i) = self.differs.filter(|_| req.typed_words_first != Some(false)) {
            return Err(invalid_input(format!(
                "invalid search: indexes '{}' and '{}' differ in their setting `typed_words_first`, so their scores do not compare; send `\"typed_words_first\": false` with the search, or make both with the same setting",
                self.names[0], self.names[i]
            )));
        }
        whole(|| {
            // One clock for capture and execution, so both share the request's time budget.
            let clock = req.clock();
            let want_docs =
                req.include_private && req.include_docs && self.schema().fields.has_private();
            let (now, primary_now, priv_schema) = if want_docs {
                let (private, primary, schema) = self.pairs(&clock)?;
                (private, Some(primary), Some(schema))
            } else {
                let (now, schema) = self.now(req.include_private, &clock)?;
                (now, None, schema)
            };
            let keys = self.mapper().has_string_ids();
            let req = &*self.with_number(req);
            let allow_first = want_docs && clock.used_bytes() == 0;
            let effective = if want_docs {
                Cow::Owned(SearchRequest { include_docs: false, ..req.clone() })
            } else {
                Cow::Borrowed(req)
            };
            let schema = priv_schema.as_ref().unwrap_or_else(|| self.schema());
            let mut found =
                execute_spelled(&self.parts(&now, &clock), schema, &effective, keys, false)?;
            if let Some(primaries) = primary_now {
                let ticks = crate::clock::Ticks::new(&clock);
                let per_index_filters: Vec<Cow<'_, crate::doc::FilterSpec>> = self
                    .engines
                    .iter()
                    .map(|eng| {
                        eng.mapper()
                            .id_key()
                            .map_or(Cow::Borrowed(&req.filter), |k| req.filter.with_id_key(k))
                    })
                    .collect();
                let mut hydrated = 0usize;
                let mut hydrate = |index: Option<&str>,
                                   id: u64,
                                   doc: &mut Option<crate::DocInput>|
                 -> io::Result<()> {
                    if req.only_doc.is_some_and(|only| id != only) {
                        return Ok(());
                    }
                    let is_first = allow_first && hydrated == 0;
                    if !is_first {
                        clock.check_room();
                    }
                    ticks.look();
                    if let Some(pos) = index.and_then(|n| self.names.iter().position(|&k| k == n)) {
                        let filter = &per_index_filters[pos];
                        let hydrated = crate::EngineCore::get_doc_in_snap(&primaries[pos], id)?;
                        *doc = hydrated.filter(|doc| filter.is_empty() || filter.matches_doc(doc));
                    }
                    clock
                        .takes_doc(|| doc.as_ref().map_or(0, crate::doc::doc_text_bytes), is_first);
                    hydrated += 1;
                    Ok(())
                };
                for (i, hit) in found.hits.iter_mut().enumerate() {
                    hydrate(hit.index.as_deref(), hit.id, &mut hit.doc)?;
                    if let Some(group) = found.groups.as_deref_mut().and_then(|g| g.get_mut(i)) {
                        for sub in &mut group.group_hits {
                            hydrate(sub.index.as_deref(), sub.id, &mut sub.doc)?;
                        }
                    }
                }
            }
            found.include_private = req.include_private;
            Ok(found)
        })
    }

    /// Each index has its own numbers for text IDs, and `after` ends with a text ID and the index that has it.
    fn with_number<'r>(&self, req: &'r SearchRequest) -> Cow<'r, SearchRequest> {
        let [.., After::Text(id), After::Index(index)] = &*req.after else {
            return Cow::Borrowed(req);
        };
        // What is after an index that is not there does not depend on the number.
        let key = self.engines.get(*index).and_then(|engine| engine.mapper().id_key());
        let number = After::Id(key.map_or(0, |key| key.number_of(id)));
        let values = req.after[..req.after.len() - 2].iter().cloned();
        let after = values.chain([number, After::Index(*index)]).collect();
        Cow::Owned(SearchRequest { after, ..req.clone() })
    }

    /// Like [`crate::EngineCore::complete`].
    pub fn complete(&self, req: &CompleteRequest) -> io::Result<Completions> {
        self.schema().check_customer_filter(&req.filter)?;
        whole(|| {
            let clock = req.clock();
            let (now, priv_schema) = self.now(req.include_private, &clock)?;
            let limit = req.limit.clamp(1, MAX_COMPLETIONS);
            let parts = self.parts(&now, &clock);
            let schema = priv_schema.as_ref().unwrap_or_else(|| self.schema());
            let completions = complete(&parts, schema, &req.q, &req.filter, limit)?;
            Ok(Completions { completions })
        })
    }

    fn parts<'b>(&'b self, now: &'b [Arc<EngineSnapshot>], clock: &'b Clock) -> Vec<Part<'b>> {
        let part =
            |((name, engine), s): ((&&'b str, &&'a TalonEngine), &'b Arc<EngineSnapshot>)| {
                Part::new(Some(*name), &s.segments, &s.tombstones, &s.l0, clock)
                    .with_id_key(engine.mapper().id_key())
            };
        self.names.iter().zip(&self.engines).zip(now).map(part).collect()
    }
}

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

/// Snapshots taken as one published state: the searched views, the primary views when they are
/// wanted for hydration, and their full-view schema when active.
type Captured = (Vec<Arc<EngineSnapshot>>, Option<Vec<Arc<EngineSnapshot>>>, Option<IndexSchema>);

/// Indexes with the same settings that are searched together, each under a name.
///
/// A search finds what one index with all their documents finds, captured as one published state
/// across the indexes in this process. How rare a word is, which words a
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

    /// What each index has now, plus the companion full-view schema when `include_private` is active.
    ///
    /// Capture is optimistic and never waits for a writer: load every snapshot, read each
    /// primary's companion-sync stamp, load every snapshot again, and accept the first set only
    /// if every `Arc` is identical. The first set stays alive during validation, so its
    /// addresses cannot be reused, and every publish stores a freshly allocated snapshot — an
    /// identical `Arc` therefore means nothing published to that index between its two loads.
    /// The moment of the last first-pass load then had every first-pass snapshot published at
    /// once, which is the state the search runs on. For a private pair the stamp is read
    /// between the passes and must equal the captured primary: it is recorded only after the
    /// companion publish for that primary completes, so an accepted pair belongs to one
    /// completed write. A primary marked half-published after its companion resolution fails
    /// the capture closed instead of accepting such a pair. Readers refreshed once, companion
    /// before its primary, keep the ordering a live reader needs: its companion cannot advance
    /// past the primary it hydrates from. The primary is refreshed only when `want_primaries`.
    /// Retries are bounded by `clock`, whose time starts here, before any refresh or load.
    ///
    /// This is one published state for handles in this process. A move made of two separate
    /// writes can still be observed between them — in neither index, or in both if inserted
    /// first — because those are published states too. Handles in other processes publish
    /// independently and are not captured at one moment.
    fn now(
        &self,
        include_private: bool,
        want_primaries: bool,
        clock: &Clock,
    ) -> io::Result<Captured> {
        crate::clock::Ticks::new(clock).look();
        // Kept alive until capture ends so a companion engine cannot stop while it is read.
        let mut companions: Vec<Option<Arc<TalonEngine>>> = Vec::with_capacity(self.engines.len());
        let mut targets: Vec<Arc<crate::EngineCore>> = Vec::with_capacity(self.engines.len());
        for &engine in &self.engines {
            let priv_eng = if include_private { engine.private_engine()? } else { None };
            let target: &crate::EngineCore = priv_eng.as_deref().map_or(engine, |p| p);
            target.maybe_refresh_reader()?;
            if want_primaries {
                engine.maybe_refresh_reader()?;
            }
            targets.push(match &priv_eng {
                Some(p) => Arc::clone(&p.core),
                None => Arc::clone(&engine.core),
            });
            companions.push(priv_eng);
        }
        let priv_schema = if include_private { Some(targets[0].schema().clone()) } else { None };
        let load_all = || {
            let snaps: Vec<Arc<EngineSnapshot>> =
                targets.iter().map(|core| core.snap.load_full()).collect();
            let primaries: Vec<Option<Arc<EngineSnapshot>>> = if include_private {
                self.engines.iter().map(|e| Some(e.snap.load_full())).collect()
            } else {
                vec![None; self.engines.len()]
            };
            (snaps, primaries)
        };
        loop {
            crate::clock::Ticks::new(clock).look();
            let first = load_all();
            let stamps: Vec<Option<(u64, u64)>> = if include_private {
                self.engines.iter().map(|e| *e.private_synced.lock()).collect()
            } else {
                Vec::new()
            };
            let second = load_all();
            if include_private {
                for (i, &engine) in self.engines.iter().enumerate() {
                    if companions[i].is_some()
                        && engine.half_published.load(std::sync::atomic::Ordering::Acquire)
                    {
                        return Err(io::Error::other(crate::private_out_of_sync()));
                    }
                }
            }
            let same = first.0.iter().zip(&second.0).all(|(a, b)| Arc::ptr_eq(a, b))
                && first.1.iter().zip(&second.1).all(|(a, b)| match (a, b) {
                    (Some(x), Some(y)) => Arc::ptr_eq(x, y),
                    (None, None) => true,
                    _ => false,
                });
            let synced =
                stamps.iter().zip(&first.1).all(|(stamp, primary)| match (stamp, primary) {
                    (Some(stamp), Some(primary)) => {
                        *stamp == (primary.generation, primary.wal_offset)
                    }
                    _ => true,
                });
            if same && synced {
                let (snaps, primaries) = first;
                let primaries: Option<Vec<Arc<EngineSnapshot>>> = if want_primaries {
                    Some(
                        primaries
                            .into_iter()
                            .map(|p| p.expect("loaded whenever include_private is active"))
                            .collect(),
                    )
                } else {
                    None
                };
                return Ok((snaps, primaries, priv_schema));
            }
            #[cfg(not(target_family = "wasm"))]
            std::thread::yield_now();
        }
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
            let use_private = req.include_private && self.schema().fields.has_private();
            // One clock for capture and execution, so both share the request's time budget.
            let clock = req.clock();
            // Companion and primary snapshots are validated as one completed pair (see `now`).
            let (now, primaries, priv_schema) =
                self.now(use_private, use_private && req.include_docs, &clock)?;
            let primary_now = if use_private && req.include_docs { primaries } else { None };
            let keys = self.mapper().has_string_ids();
            let req = &*self.with_number(req);
            let want_docs = use_private && req.include_docs;
            let allow_first = want_docs && req.clock().used_bytes() == 0;
            let effective = if want_docs {
                Cow::Owned(SearchRequest { include_docs: false, ..req.clone() })
            } else {
                Cow::Borrowed(req)
            };
            let schema = priv_schema.as_ref().unwrap_or_else(|| self.schema());
            let mut found =
                execute_spelled(&self.parts(&now, &clock), schema, &effective, keys, false)?;
            if let Some(primaries) = primary_now {
                let clock = req.clock();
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
            let use_private = req.include_private && self.schema().fields.has_private();
            let clock = req.clock();
            let (now, _primaries, priv_schema) = self.now(use_private, false, &clock)?;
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

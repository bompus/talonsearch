//! Several indexes that are searched as one.

#[cfg(test)]
mod tests;

use crate::checked::whole;
use crate::clock::Clock;
use crate::doc::{CompleteRequest, Completions, SearchRequest, SearchResponse, MAX_COMPLETIONS};
use crate::mapping::DocMapper;
use crate::own::After;
use crate::query::{complete, execute_corrected, Part};
use crate::schema::IndexSchema;
use crate::{EngineSnapshot, TalonEngine};
use std::borrow::Cow;
use std::io;
use std::sync::Arc;

/// The most indexes in one search.
pub const MAX_INDEXES: usize = 64;

/// Indexes with the same settings that are searched together, each under a name.
///
/// A search finds what one index with all their documents finds. How rare a word is, which words a
/// prefix, a part or a typo stands for, and how a word is corrected or completed is decided by all of
/// them together. An ID that two of them have counts as two documents.
#[derive(Debug)]
pub struct SeveralIndexes<'a> {
    names: Vec<&'a str>,
    engines: Vec<&'a TalonEngine>,
}

impl<'a> SeveralIndexes<'a> {
    /// Fails without an index, for one that is named twice, and for ones with different settings.
    pub fn new(indexes: Vec<(&'a str, &'a TalonEngine)>) -> Result<Self, String> {
        Self::check_count(indexes.len())?;
        let (names, engines): (Vec<_>, Vec<_>) = indexes.into_iter().unzip();
        for (i, name) in names.iter().enumerate() {
            if names[..i].contains(name) {
                return Err(format!("index '{name}' is named twice"));
            }
            if let Some(setting) = engines[0].schema().differs_in(engines[i].schema()) {
                return Err(format!(
                    "indexes '{}' and '{name}' cannot be searched together: their `{setting}` differs",
                    names[0]
                ));
            }
        }
        Ok(Self { names, engines })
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

    /// What each index has now.
    fn now(&self) -> io::Result<Vec<Arc<EngineSnapshot>>> {
        let now = |engine: &&TalonEngine| {
            engine.maybe_refresh_reader()?;
            Ok(engine.snap.load_full())
        };
        self.engines.iter().map(now).collect()
    }

    /// Like [`crate::EngineCore::search`]. Each hit names its index. Equal scores come in the order of a single
    /// index, and what is still equal in the order of the indexes.
    pub fn search(&self, req: &SearchRequest) -> io::Result<SearchResponse> {
        whole(|| {
            let now = self.now()?;
            let keys = self.mapper().has_string_ids();
            let req = &*self.with_number(req);
            execute_corrected(&self.parts(&now, &req.clock()), self.schema(), req, keys, false)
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
        whole(|| {
            let now = self.now()?;
            let limit = req.limit.clamp(1, MAX_COMPLETIONS);
            let clock = req.clock();
            let parts = self.parts(&now, &clock);
            let completions = complete(&parts, self.schema(), &req.q, &req.filter, limit)?;
            Ok(Completions { completions })
        })
    }

    fn parts<'b>(&'b self, now: &'b [Arc<EngineSnapshot>], clock: &'b Clock) -> Vec<Part<'b>> {
        let part = |(name, s): (&&'b str, &'b Arc<EngineSnapshot>)| {
            Part::new(Some(*name), &s.segments, &s.tombstones, &s.l0, clock)
        };
        self.names.iter().zip(now).map(part).collect()
    }
}

//! The own fields of documents in memory, and of those that a segment is made of.

use super::filter::{Check, OwnFilter};
use super::values::{empty_key, number_key, read_new, text_key, Extras, SortKey, Values};
use super::{DiskOrder, FieldKind};
use crate::clock::Ticks;
use crate::doc::FilterSpec;
use crate::schema::IndexSchema;
use crate::segment::ArenaStrMap;
use std::io;

/// The first (lowest) value of an own field for one document in memory.
#[derive(Debug, Clone, Copy)]
pub(crate) enum OwnFirst<'a> {
    Text(&'a str),
    Number(f64),
}

/// The values of some documents, a list for each field. Nothing when the index has no own fields.
#[derive(Debug, Default)]
pub(crate) struct Table {
    order: DiskOrder,
    /// Of each document that `keep_key` was called for.
    keys: Vec<SortKey>,
    /// See `texts_in_filters`.
    texts_in: [Option<usize>; 4],
    pub(super) fields: Vec<Field>,
}

#[derive(Debug)]
pub(super) struct Field {
    name: String,
    pub(super) kind: FieldKind,
    /// The different texts, in no order.
    pub(super) texts: ArenaStrMap<()>,
    /// The values of one document after another, in their order. Of a text its place in `texts`.
    pub(super) values: Vec<f64>,
    /// Where those of each document end.
    pub(super) ends: Vec<u32>,
    has_several: bool,
}

impl Field {
    pub(super) fn of(&self, place: usize) -> &[f64] {
        let start = place.checked_sub(1).map_or(0, |before| self.ends[before]);
        &self.values[start as usize..self.ends[place] as usize]
    }

    fn number_of(&mut self, text: &str) -> usize {
        self.texts.get_idx(text).unwrap_or_else(|| self.texts.insert(text, ()))
    }
}

impl Table {
    fn begin<'a>(&mut self, fields: impl Iterator<Item = (&'a str, FieldKind)>, order: DiskOrder) {
        if self.fields.is_empty() {
            self.order = order;
            let new = |(name, kind): (&str, FieldKind)| Field {
                name: name.to_owned(),
                kind,
                texts: ArenaStrMap::with_capacity(0),
                values: Vec::new(),
                ends: Vec::new(),
                has_several: false,
            };
            self.fields = fields.map(new).collect();
        }
    }

    fn place_of(&self, wanted: (&str, FieldKind)) -> Option<usize> {
        self.fields.iter().position(|field| (field.name.as_str(), field.kind) == wanted)
    }

    pub(super) fn field(&self, wanted: (&str, FieldKind)) -> Option<&Field> {
        self.place_of(wanted).map(|at| &self.fields[at])
    }

    pub(crate) fn has_several(&self, field: (&str, FieldKind)) -> bool {
        self.field(field).is_some_and(|field| field.has_several)
    }

    /// The first (lowest) value of `wanted` for the document at `place`, or `None` when missing.
    /// For multi-valued text fields, selects the lowest value in ascending text-sort order
    /// (`lowercase`, tie-breaking by raw text bytes), matching [`super::file::FirstValueReader`].
    pub(crate) fn first_value(
        &self,
        wanted: (&str, FieldKind),
        place: usize,
    ) -> Option<OwnFirst<'_>> {
        let field = self.field(wanted)?;
        let values = field.of(place);
        let &first = values.first()?;
        if field.kind == FieldKind::Text {
            let mut best = field.texts.text(first as usize);
            if values.len() > 1 {
                let mut best_lower = crate::analyzer::lowercase(best);
                for &v in &values[1..] {
                    let text = field.texts.text(v as usize);
                    let lower = crate::analyzer::lowercase(text);
                    if lower < best_lower || (lower == best_lower && text < best) {
                        best = text;
                        best_lower = lower;
                    }
                }
            }
            Some(OwnFirst::Text(best))
        } else {
            Some(OwnFirst::Number(first))
        }
    }

    /// Whether own fields decide where a document goes among equal ones.
    pub(crate) const fn is_ordered(&self) -> bool {
        self.order[0].is_some() || self.order[1].is_some()
    }

    /// Adds a document with this title, code and body and these extra fields. After an error it has what could
    /// be read.
    ///
    /// Apart from the loops over documents and their words, which are slower with it inside.
    #[inline(never)]
    pub(crate) fn push(
        &mut self,
        schema: &IndexSchema,
        texts: [&str; 4],
        extra: &Extras<'_>,
    ) -> io::Result<()> {
        let fields = &schema.fields.own;
        if self.fields.is_empty() {
            self.begin(fields.iter(), schema.fields.disk_places());
            self.texts_in = schema.fields.texts_in_filters();
        }
        let mut is_full = false;
        let done = read_new(fields, self.texts_in, texts, extra, |at, values| {
            let field = &mut self.fields[at];
            match values {
                Values::Texts(texts) => {
                    for text in texts.iter() {
                        let number = field.number_of(text);
                        field.values.push(number as f64);
                    }
                }
                Values::Numbers(numbers) => field.values.extend_from_slice(&numbers),
            }
        });
        for field in &mut self.fields {
            // Leaves room for the longest document that can follow.
            let before = field.ends.last().map_or(0, |end| *end as usize);
            field.has_several |= field.values.len() > before + 1;
            is_full |= field.values.len() > (u32::MAX / 2) as usize || field.texts.is_full();
            field.ends.push(field.values.len() as u32);
        }
        if is_full {
            return Err(io::Error::other("too many values of own fields at once"));
        }
        done.map_err(crate::invalid_input)
    }

    /// Adds the documents of another table after its own.
    pub(crate) fn append(&mut self, other: &Self) {
        self.begin(other.fields.iter().map(|f| (f.name.as_str(), f.kind)), other.order);
        for (field, new) in self.fields.iter_mut().zip(&other.fields) {
            let base = field.values.len() as u32;
            if new.kind == FieldKind::Text {
                let texts = (0..new.texts.len()).map(|at| new.texts.text(at));
                let numbers: Vec<f64> = texts.map(|text| field.number_of(text) as f64).collect();
                field.values.extend(new.values.iter().map(|&value| numbers[value as usize]));
            } else {
                field.values.extend_from_slice(&new.values);
            }
            field.has_several |= new.has_several;
            field.ends.extend(new.ends.iter().map(|end| base + end));
        }
        self.keys.extend_from_slice(&other.keys);
    }

    /// The conditions of a filter for the documents here, each with the place of its field.
    pub(crate) fn checks(&self, filter: &FilterSpec, ticks: &Ticks<'_>) -> Vec<(usize, Check)> {
        let check = |own: &OwnFilter| {
            ticks.tick(1);
            let Some(at) = self.place_of(own.field()) else { return (0, Check::nothing()) };
            (
                at,
                Check::new(own, |text| {
                    ticks.tick(1);
                    self.fields[at].texts.get_idx(text)
                }),
            )
        };
        filter.own.iter().map(check).collect()
    }

    /// Whether the document at a place passes all of `checks`.
    #[inline]
    pub(crate) fn passes(&self, place: u32, checks: &[(usize, Check)]) -> bool {
        checks.iter().all(|(field, check)| {
            let field = self.fields.get(*field);
            check.passes(field.map_or(&[], |field| field.of(place as usize)))
        })
    }

    /// The key that `keep_key` made for the document at a place. `None` when own fields decide nothing.
    #[inline]
    pub(crate) fn sort_key(&self, place: u32) -> Option<SortKey> {
        let key = self.keys.get(place as usize).copied();
        debug_assert_eq!(key.is_some(), self.is_ordered());
        key
    }

    /// Makes the `sort_key` of the last document, which searches compare more often than it changes.
    pub(crate) fn keep_key(&mut self) {
        if let Some(place) = self.fields.first().and_then(|field| field.ends.len().checked_sub(1)) {
            if self.is_ordered() {
                self.keys.push(self.key_at(place));
            }
        }
    }

    /// As `sort_key_of` the document at a place.
    fn key_at(&self, place: usize) -> SortKey {
        self.order.map(|at| {
            let Some(field) = at.and_then(|at| self.fields.get(at)) else { return 0 };
            let values = field.of(place);
            match (field.kind, values.first(), values.last()) {
                (FieldKind::Text, Some(&first), _) => text_key(field.texts.text(first as usize)),
                (_, _, Some(&last)) => number_key(Some(last)),
                (kind, ..) => empty_key(kind),
            }
        })
    }
}

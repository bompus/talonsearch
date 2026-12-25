//! Says how a plain search would be spelled right, and leaves its results as they are.

use super::correct::{as_documents_write_it, corrections};
use crate::analyzer::lowercase;
use crate::doc::{FieldMask, QueryKind, SearchRequest};
use crate::mapping::DocMapper;
use crate::memtable::L0Memtable;
use crate::parser::parse_noting_words;
use crate::schema::IndexSchema;
use crate::segment::{MmapSegment, SegmentTombstones};
use std::borrow::Cow;
use std::sync::Arc;

/// The text of `req` with its misspelled words replaced, if there are any.
pub(super) fn did_you_mean(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    l0: &L0Memtable,
    schema: &IndexSchema,
    req: &SearchRequest,
) -> Option<String> {
    let mut corrected = corrections(segments, tombstones, l0, schema, req);
    if !req.filter.is_empty() {
        corrected.retain_mut(|c| {
            let seen = as_documents_write_it(segments, tombstones, l0, schema, &req.filter, c);
            seen.map(|w| c.taken_for = w).is_some()
        });
    }
    if corrected.is_empty() {
        return None;
    }
    let QueryKind::Terms { terms, require_all, field_mask, .. } = &req.query else {
        return None;
    };
    let typed = match &req.typed {
        Some(text) => Cow::Borrowed(text),
        None => Cow::Owned(as_text(terms, *require_all, *field_mask)),
    };
    let mapper = DocMapper::new(schema);
    let read = mapper.rewrite_query(&typed);
    let mut words = Vec::new();
    // A structured search can have words that no text stands for, such as one with a space in it.
    match parse_noting_words(&read, 1, |w| words.push(w)).query {
        QueryKind::Terms { terms: t, require_all: all, field_mask: fields, .. }
            if fields == *field_mask
                && (all == *require_all || terms.len() == 1)
                && terms.iter().map(|t| lowercase(t)).eq(t.iter().cloned()) => {}
        _ => return None,
    }
    let mut text = typed.clone().into_owned();
    for word in words.into_iter().rev() {
        let lower = lowercase(word);
        if let Some(c) = corrected.iter().find(|c| c.word == lower) {
            // Only the names of fields, at the start, can differ between `typed` and `read`.
            let to_end = read.len() - (word.as_ptr().addr() - read.as_ptr().addr());
            let start = typed.len() - to_end;
            text.replace_range(start..start + word.len(), &c.taken_for);
        }
    }
    Some(text)
}

fn as_text(terms: &[String], require_all: bool, fields: FieldMask) -> String {
    let fields = match fields {
        FieldMask::All => "",
        FieldMask::TitleAndCode => "@(title,code) ",
        FieldMask::Title => "@title ",
        FieldMask::Code => "@code ",
        FieldMask::Body => "@body ",
    };
    format!("{fields}{}", terms.join(if require_all { " AND " } else { " " }))
}

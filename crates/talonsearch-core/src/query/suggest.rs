//! Says how a plain search would be spelled right, and leaves its results as they are.

use super::correct::{corrections, is_of};
use super::Part;
use crate::analyzer::{is_cjk_compound, lowercase, words_grouped_cjk};
use crate::combined::text_of;
use crate::doc::{QueryKind, SearchRequest};
use crate::mapping::DocMapper;
use crate::schema::IndexSchema;
use crate::text_query;
use std::borrow::Cow;
use std::io;

/// The text of `req` with its misspelled words replaced, if there are any.
pub(super) fn did_you_mean(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    req: &SearchRequest,
) -> io::Result<Option<String>> {
    let corrected = corrections(parts, schema, req)?;
    if corrected.is_empty() {
        return Ok(None);
    }
    let typed = match &req.typed {
        Some(text) => Cow::Borrowed(text),
        None => Cow::Owned(text_of(&req.query)),
    };
    let read = text_query::read(&typed, &DocMapper::new(schema));
    // A structured search can have words that no text stands for, such as one with a space in it.
    if req.typed.is_none() && !is_same_list(&req.query, &read.tree) {
        return Ok(None);
    }
    let mut text = typed.clone().into_owned();
    let mut replaced = false;
    let base = typed.as_ptr().addr();
    let mut replace_span = |span: &str| {
        if let Some(c) = corrected.iter().find(|c| is_of(c, span)) {
            let start = span.as_ptr().addr() - base;
            text.replace_range(start..start + span.len(), &c.taken_for);
            replaced = true;
        }
    };
    for word in read.words.into_iter().rev() {
        if is_cjk_compound(word) {
            let pieces: Vec<&str> = words_grouped_cjk(word).collect();
            for piece in pieces.into_iter().rev() {
                replace_span(piece);
            }
        } else {
            replace_span(word);
        }
    }
    Ok((replaced && text != *typed).then_some(text))
}

fn is_same_list(asked: &QueryKind, read: &QueryKind) -> bool {
    let list = |query: &QueryKind| match query {
        QueryKind::Terms { terms, require_all, field_mask, .. } => {
            let words: Vec<String> = terms.iter().map(|t| lowercase(t)).collect();
            Some((*require_all && words.len() > 1, *field_mask, words))
        }
        _ => None,
    };
    list(asked).is_some() && list(asked) == list(read)
}

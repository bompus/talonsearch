//! What a block of `docstore.bin` has once it is unpacked: a few documents, one column for each of their fields.
//!
//! Values of one field pack better beside each other, and take less work. A column that no document has something
//! in is left out. What `DocInput::extra` has is a row of values for each document. `docstore.idx` has their names, for
//! all blocks with the same ones, and any other block has its own.

use super::{text_of, DocInputBorrowed};
use crate::codec::write_varint;
use crate::doc::DocInput;
use crate::json::plain_fields;
use crate::own::Extras;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::Arc;

const CUSTOMER: u16 = 1;
const YEAR: u16 = 1 << 1;
const CATEGORY: u16 = 1 << 2;
const STATUS: u16 = 1 << 3;
const TITLE: u16 = 1 << 4;
const CODE: u16 = 1 << 5;
const KEY: u16 = 1 << 6;
const EXTRA: u16 = 1 << 7;
const HEADING: u16 = 1 << 8;
/// Of what every block has.
const BODY: u16 = 0;
/// Stored in bit 7 of `raw[0]` (the document count byte) when any document in the block has a
/// heading. Older formats never set bit 7 (`DOC_STORE_BLOCK_SIZE` is 8), so 3-field blocks stay
/// bit-for-bit compatible with earlier versions.
const HAS_HEADING_BIT: u8 = 0x80;

/// How many documents a raw unpacked block declares.
#[inline]
pub(super) fn block_count(raw: &[u8]) -> Option<usize> {
    Some(usize::from(*raw.first()? & !HAS_HEADING_BIT))
}

/// In place of the names of a block: none, as each `extra` is as it was sent, or those of the segment. Any other
/// number is one more than there are names.
const NO_NAMES: u8 = 0;
const SAME_NAMES: u8 = 1;

/// Writes the documents to `raw`: how many, where the bodies begin, which columns there are, and the columns. `names`
/// are those of the segment.
pub(super) fn pack(docs: &[DocInputBorrowed<'_>], names: &[u8], raw: &mut Vec<u8>) {
    raw.clear();
    debug_assert!(docs.len() < usize::from(HAS_HEADING_BIT));
    raw.push(docs.len() as u8);
    raw.extend_from_slice(&[0; 5]);
    let mut has: u16 = 0;
    if docs.iter().any(|d| d.tenant_id > 0) {
        has |= CUSTOMER;
        for doc in docs {
            write_varint(doc.tenant_id, raw);
        }
    }
    if docs.iter().any(|d| d.year > 0) {
        has |= YEAR;
        for doc in docs {
            write_varint(doc.year, raw);
        }
    }
    has |= pack_texts(CATEGORY, docs, raw, |d| &d.category);
    has |= pack_texts(STATUS, docs, raw, |d| &d.status);
    has |= pack_texts(TITLE, docs, raw, |d| &d.title);
    has |= pack_texts(CODE, docs, raw, |d| &d.code);
    has |= pack_texts(HEADING, docs, raw, |d| &d.heading);
    has |= pack_texts(KEY, docs, raw, |d| &d.key);
    if docs.iter().any(|d| !d.extra.is_empty()) {
        has |= EXTRA;
        pack_extras(docs, names, raw);
    }
    let bodies = raw.len() as u32;
    // The longest are the last ones, so that nobody has to pass over them.
    pack_texts(BODY, docs, raw, |d| &d.body);
    if has & HEADING != 0 {
        raw[0] |= HAS_HEADING_BIT;
    }
    raw[1..5].copy_from_slice(&bodies.to_le_bytes());
    raw[5] = has as u8;
}

/// Gives the column, or 0 when it is left out.
#[inline]
fn pack_texts<'d, 'a>(
    column: u16,
    docs: &'d [DocInputBorrowed<'a>],
    raw: &mut Vec<u8>,
    text: impl Fn(&'d DocInputBorrowed<'a>) -> &'d str,
) -> u16 {
    if column != BODY && docs.iter().all(|d| text(d).is_empty()) {
        return 0;
    }
    for doc in docs {
        write_bytes(text(doc).as_bytes(), raw);
    }
    column
}

fn write_bytes(bytes: &[u8], raw: &mut Vec<u8>) {
    write_varint(bytes.len() as u32, raw);
    raw.extend_from_slice(bytes);
}

/// `DocInput::extra` of a document that is written.
pub(crate) enum Extra<'a> {
    Json(Cow<'a, str>),
    /// As a block had it, to be written to another one.
    Row(Row<'a>),
}

/// The values of a document, one after the other for all names of its block.
///
/// Each is JSON, with its length before it. 0 stands for no such field. A name is as JSON has it too, with the comma
/// before it and the colon behind it, so that a document is put together from few pieces.
#[derive(Clone)]
pub(crate) struct Row<'a> {
    /// As a block has them, each with its length before it. With none, the values are an empty `extra`.
    names: Arc<[u8]>,
    values: Cow<'a, [u8]>,
}

impl Default for Extra<'_> {
    fn default() -> Self {
        Self::Json(Cow::Borrowed(""))
    }
}

impl Extra<'_> {
    pub(crate) fn json(&self) -> Cow<'_, str> {
        match self {
            Self::Json(json) => Cow::Borrowed(json),
            Self::Row(row) => json_of(&row.names, &row.values).unwrap_or_default().into(),
        }
    }

    pub(crate) fn into_json(self) -> String {
        match self {
            Self::Json(json) => json.into_owned(),
            Self::Row(_) => self.json().into_owned(),
        }
    }

    /// About how many bytes it takes in a block.
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Json(json) => json.len(),
            Self::Row(row) => row.names.len() + row.values.len(),
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Json(json) => json.is_empty(),
            Self::Row(row) => row.values.iter().all(|&len| len == 0),
        }
    }
}

/// Rows are kept beside the documents until the segment is written, so a larger `extra` stays as it is.
const LARGEST_ROW: usize = 64 * 1024;
const MAX_ROW_NAMES: usize = 1024;
const MAX_PACKED_NAMES_BYTES: usize = 64 * 1024;
const MAX_NAME_REBUILDS: u32 = 32;

/// The rows of documents that a segment is made of.
#[derive(Default)]
pub(super) struct Rows {
    /// The names of each row, and where its values end. `None` for a document whose `extra` stays as it is.
    ends: Vec<(Option<Arc<[u8]>>, usize)>,
    values: Vec<u8>,
    /// Those that the last rows have, in order, and as a block has them.
    names: Vec<String>,
    packed_names: Option<Arc<[u8]>>,
    rebuilds: u32,
}

impl Rows {
    pub(super) fn add(&mut self, extra: &Extras<'_>) {
        let start = self.values.len();
        let row = self.add_row(extra);
        if row.is_none() {
            self.values.truncate(start);
        }
        self.ends.push((row, self.values.len()));
    }

    fn add_row(&mut self, extra: &Extras<'_>) -> Option<Arc<[u8]>> {
        if extra.json.len() > LARGEST_ROW {
            return None;
        }
        let fields = extra.fields.as_ref().ok()?;
        let start = self.values.len();
        // The second time, every name is there.
        for _ in 0..2 {
            let (mut names, mut len) = (self.names.iter(), usize::from(!fields.is_empty()));
            let are_all = fields.iter().all(|(name, value)| {
                len += name.len() + value.len() + 4;
                let absent = names.position(|own| own == name);
                self.values.resize(self.values.len() + absent.unwrap_or(0), 0);
                write_bytes(value.as_bytes(), &mut self.values);
                absent.is_some()
            });
            if are_all {
                self.values.resize(self.values.len() + names.count(), 0);
                // With other names, as it can have in JSON, or white space, it could not be put together again.
                return (len == extra.json.len() && i32::try_from(len).is_ok()).then(|| {
                    Arc::clone(self.packed_names.get_or_insert_with(|| [NO_NAMES].into()))
                });
            }
            self.values.truncate(start);
            if !fields.is_sorted_by(|(a, _), (b, _)| a < b) {
                return None;
            }
            if self.rebuilds >= MAX_NAME_REBUILDS {
                return None;
            }
            let new_count = fields
                .iter()
                .filter(|(name, _)| {
                    self.names.binary_search_by(|own| own.as_str().cmp(name)).is_err()
                })
                .count();
            if self.names.len() + new_count > MAX_ROW_NAMES {
                return None;
            }
            let current_packed = self.packed_names.as_deref().map_or(0, <[u8]>::len);
            let added_bytes: usize = fields
                .iter()
                .filter(|(name, _)| {
                    self.names.binary_search_by(|own| own.as_str().cmp(name)).is_err()
                })
                .map(|(name, _)| name.len() + 8)
                .sum();
            if current_packed + added_bytes > MAX_PACKED_NAMES_BYTES {
                return None;
            }
            for (name, _) in fields {
                if let Err(at) = self.names.binary_search_by(|own| own.as_str().cmp(name)) {
                    self.names.insert(at, name.clone().into_owned());
                }
            }
            let mut packed = Vec::new();
            write_names(&self.names, &mut packed);
            self.packed_names = Some(packed.into());
            self.rebuilds += 1;
        }
        None
    }

    /// The row of a document. `None` for one whose `extra` stays as it is.
    pub(super) fn get(&self, at: usize) -> Option<Extra<'_>> {
        let (names, end) = self.ends.get(at)?;
        let start = at.checked_sub(1).map_or(0, |before| self.ends[before].1);
        let values = Cow::Borrowed(&self.values[start..*end]);
        Some(Extra::Row(Row { names: Arc::clone(names.as_ref()?), values }))
    }
}

fn write_names(names: &[impl AsRef<[u8]>], out: &mut Vec<u8>) {
    write_varint(names.len() as u32 + 1, out);
    for name in names {
        let name = name.as_ref();
        write_varint(name.len() as u32 + 4, out);
        out.extend_from_slice(b",\"");
        out.extend_from_slice(name);
        out.extend_from_slice(b"\":");
    }
}

/// Calls `each` with the name and the value of every field in a row.
#[inline]
fn fields_of_row<'a>(
    names: &'a [u8],
    values: &'a [u8],
    mut each: impl FnMut(&'a [u8], &'a [u8]),
) -> Option<()> {
    let (mut names, mut values) = (Bytes { raw: names, at: 0 }, Bytes { raw: values, at: 0 });
    for _ in 1..names.number()? {
        let (name, len) = (names.text()?, values.number()?);
        if len > 0 {
            each(name, values.take(len)?);
        }
    }
    (values.at == values.raw.len()).then_some(())
}

/// The row as JSON, empty without a value.
fn json_of(names: &[u8], values: &[u8]) -> Option<String> {
    // With the lengths in place of what comes last.
    let mut json = Vec::with_capacity(names.len() + values.len());
    fields_of_row(names, values, |name, value| {
        json.extend_from_slice(name);
        json.extend_from_slice(value);
    })?;
    if let Some(first) = json.first_mut() {
        *first = b'{';
        json.push(b'}');
    }
    String::from_utf8(json).ok()
}

/// How many bytes `json_of` gives.
fn json_len(names: &[u8], values: &[u8]) -> Option<usize> {
    let mut len = 0;
    fields_of_row(names, values, |name, value| len += name.len() + value.len())?;
    Some(len + usize::from(len > 0))
}

/// The names that the values of these documents have, for the blocks of a segment. Empty when a block would have none.
pub(super) fn names_of(docs: &[DocInputBorrowed<'_>]) -> Arc<[u8]> {
    // The values can be large, so they are only looked at.
    let mut names = BTreeSet::<&[u8]>::new();
    for doc in docs {
        let is_plain = match &doc.extra {
            Extra::Json(json) if json.is_empty() => Some(()),
            Extra::Json(json) => plain_fields(json, |name, _| {
                names.insert(name.as_bytes());
            }),
            Extra::Row(row) => fields_of_row(&row.names, &row.values, |name, _| {
                // Without what is around it in JSON.
                names.insert(&name[2..name.len() - 2]);
            }),
        };
        if is_plain.is_none() {
            return Arc::default();
        }
    }
    let mut packed = Vec::new();
    if !names.is_empty() {
        write_names(&names.into_iter().collect::<Vec<_>>(), &mut packed);
    }
    packed.into()
}

/// Writes the names that the values have and a row for each document. Or every `extra` as it is, when one could not
/// be put together again.
fn pack_extras(docs: &[DocInputBorrowed<'_>], of_segment: &[u8], raw: &mut Vec<u8>) {
    let row = |doc| match doc {
        &DocInputBorrowed { extra: Extra::Row(ref row), .. } => Some(row),
        _ => None,
    };
    if let Some(Row { names, .. }) = docs.first().and_then(row) {
        if docs.iter().all(|doc| row(doc).is_some_and(|row| row.names == *names)) {
            raw.extend_from_slice(if **names == *of_segment { &[SAME_NAMES] } else { names });
            for Row { values, .. } in docs.iter().filter_map(row) {
                write_bytes(values, raw);
            }
            return;
        }
    }
    let extras: Vec<_> = docs.iter().map(|doc| doc.extra.json()).collect();
    if pack_json(&extras, of_segment, raw).is_none() {
        raw.push(NO_NAMES);
        for extra in &extras {
            write_bytes(extra.as_bytes(), raw);
        }
    }
}

/// `None`, and nothing written, when one has another form than those that this program writes.
fn pack_json(extras: &[Cow<'_, str>], of_segment: &[u8], raw: &mut Vec<u8>) -> Option<()> {
    let (mut names, mut values) = (Vec::<&str>::new(), Vec::new());
    let mut ends = Vec::with_capacity(extras.len());
    for extra in extras {
        if extra.len() > i32::MAX as usize {
            return None;
        }
        if !extra.is_empty() {
            let (mut last, mut at, mut is_sorted) = (None, 0, true);
            plain_fields(extra, |name, value| {
                is_sorted &= last < Some(name);
                last = Some(name);
                // Most have the same names. Each new one moves those behind it, so many stay JSON.
                if names.get(at) != Some(&name) && names.len() <= MAX_ROW_NAMES {
                    at = names.binary_search(&name).unwrap_or_else(|at| {
                        names.insert(at, name);
                        at
                    });
                }
                at += 1;
                values.push((name, value));
            })?;
            (is_sorted && names.len() <= MAX_ROW_NAMES).then_some(())?;
        }
        ends.push(values.len());
    }
    let from = raw.len();
    write_names(&names, raw);
    if raw[from..] == *of_segment {
        raw.truncate(from);
        raw.push(SAME_NAMES);
    }
    let (mut row, mut next) = (Vec::with_capacity(256), 0);
    for end in ends {
        row.clear();
        let is_whole = end - next == names.len();
        for name in &names {
            let value = values[next..end].first().filter(|(own, _)| is_whole || own == name);
            let Some((_, value)) = value else {
                row.push(0);
                continue;
            };
            next += 1;
            write_bytes(value.as_bytes(), &mut row);
        }
        write_bytes(&row, raw);
    }
    Some(())
}

/// Reads what the functions above have written. `None` where it ends too early.
#[derive(Clone, Copy)]
struct Bytes<'a> {
    raw: &'a [u8],
    at: usize,
}

impl<'a> Bytes<'a> {
    #[inline]
    fn number(&mut self) -> Option<u32> {
        let &b0 = self.raw.get(self.at)?;
        self.at += 1;
        if b0 < 0x80 {
            return Some(u32::from(b0));
        }
        self.number_slow(b0)
    }

    #[cold]
    #[inline(never)]
    fn number_slow(&mut self, b0: u8) -> Option<u32> {
        let mut result = u32::from(b0 & 0x7f);
        let mut shift = 7u32;
        loop {
            let &b = self.raw.get(self.at)?;
            self.at += 1;
            if shift == 28 && b > 0x0f {
                return None;
            }
            result |= u32::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Some(result);
            }
            shift += 7;
        }
    }

    #[inline]
    fn take(&mut self, len: u32) -> Option<&'a [u8]> {
        let bytes = self.raw.get(self.at..self.at.checked_add(len as usize)?)?;
        self.at += bytes.len();
        Some(bytes)
    }

    #[inline]
    fn text(&mut self) -> Option<&'a [u8]> {
        let len = self.number()?;
        self.take(len)
    }

    /// The names of a block, empty when it has none. `of_segment` are those of the segment.
    fn names(&mut self, of_segment: &'a [u8]) -> Option<&'a [u8]> {
        let from = self.at;
        let names = match *self.take(1)?.first()? {
            NO_NAMES => return Some(&[]),
            SAME_NAMES => return Some(of_segment).filter(|names| !names.is_empty()),
            _ => &self.raw[from..],
        };
        self.at = from;
        for _ in 1..self.number()? {
            self.text()?;
        }
        names.get(..self.at - from)
    }

    /// The text after `n` others.
    #[inline]
    fn nth_text(&mut self, n: usize) -> Option<&'a [u8]> {
        for _ in 0..n {
            self.text()?;
        }
        self.text()
    }
}

/// Reads the columns of an unpacked block, one after the other in their order. `None` from any of its
/// functions when the block is damaged.
struct Columns<'a> {
    bytes: Bytes<'a>,
    count: usize,
    has: u16,
}

impl<'a> Columns<'a> {
    fn open(raw: &'a [u8]) -> Option<Self> {
        let &[count_and_flags, _, _, _, _, has_lo, ..] = raw else { return None };
        let count = usize::from(count_and_flags & !HAS_HEADING_BIT);
        let has =
            u16::from(has_lo) | if count_and_flags & HAS_HEADING_BIT != 0 { HEADING } else { 0 };
        Some(Self { bytes: Bytes { raw, at: 6 }, count, has })
    }

    /// The same for a block that has a document in this slot.
    fn open_at(raw: &'a [u8], slot: usize) -> Option<Self> {
        Self::open(raw).filter(|columns| slot < columns.count)
    }

    const fn has(&self, column: u16) -> bool {
        self.has & column == column
    }

    /// Calls `each` for every document with a number in this column.
    #[inline]
    fn numbers(&mut self, column: u16, mut each: impl FnMut(usize, u32)) -> Option<()> {
        if self.has(column) {
            for slot in 0..self.count {
                each(slot, self.bytes.number()?);
            }
        }
        Some(())
    }

    /// The same for texts.
    #[inline]
    fn texts(&mut self, column: u16, mut each: impl FnMut(usize, &'a [u8])) -> Option<()> {
        if self.has(column) {
            for slot in 0..self.count {
                each(slot, self.bytes.text()?);
            }
        }
        Some(())
    }

    /// The number of one document. Passes over the column.
    fn number_at(&mut self, column: u16, slot: usize) -> Option<u32> {
        let mut found = 0;
        self.numbers(column, |at, number| found = if at == slot { number } else { found })?;
        Some(found)
    }

    /// The same for a text.
    fn text_at(&mut self, column: u16, slot: usize) -> Option<&'a [u8]> {
        let mut found: &[u8] = &[];
        self.texts(column, |at, text| found = if at == slot { text } else { found })?;
        Some(found)
    }

    /// The names of the values in the rows, if there are rows. `of_segment` are those of the segment.
    fn names(&mut self, of_segment: &'a [u8]) -> Option<&'a [u8]> {
        if self.has(EXTRA) {
            self.bytes.names(of_segment)
        } else {
            Some(&[])
        }
    }
}

/// The document in a slot, which has this ID. The others are not read. `names` are those of the segment, as in all
/// that follow.
pub(super) fn document(raw: &[u8], names: &[u8], slot: usize, id: u64) -> Option<DocInput> {
    let mut columns = Columns::open_at(raw, slot)?;
    let (tenant_id, year) = (columns.number_at(CUSTOMER, slot)?, columns.number_at(YEAR, slot)?);
    let mut text = |column| {
        if !columns.has(column) {
            return Some(String::new());
        }
        columns.text_at(column, slot).map(|bytes| {
            if bytes.is_empty() {
                String::new()
            } else {
                text_of(bytes).into_owned()
            }
        })
    };
    let (category, status) = (text(CATEGORY)?, text(STATUS)?);
    let (title, code, heading, key) = (text(TITLE)?, text(CODE)?, text(HEADING)?, text(KEY)?);
    let names = columns.names(names)?;
    let extra = if columns.has(EXTRA) { columns.bytes.nth_text(slot)? } else { &[] };
    let extra = if names.is_empty() {
        if extra.is_empty() {
            String::new()
        } else {
            text_of(extra).into_owned()
        }
    } else {
        json_of(names, extra)?
    };
    let bodies = u32::from_le_bytes(*raw.get(1..)?.first_chunk()?) as usize;
    let body = text_of(Bytes { raw, at: bodies }.nth_text(slot)?).into_owned();
    Some(DocInput { id, tenant_id, category, status, year, code, title, heading, body, key, extra })
}

/// The documents whose slot is `live`, each with the ID that `id` has for it.
pub(super) fn documents(
    raw: &[u8],
    of_segment: &Arc<[u8]>,
    live: impl Fn(usize) -> bool,
    id: impl Fn(usize) -> u64,
) -> Option<Vec<DocInputBorrowed<'static>>> {
    let mut columns = Columns::open(raw)?;
    let mut docs: Vec<_> = (0..columns.count)
        .map(|slot| {
            live(slot).then(|| DocInputBorrowed { id: id(slot), ..DocInputBorrowed::default() })
        })
        .collect();
    let mut numbers = |column, put: fn(&mut DocInputBorrowed<'static>, u32)| {
        columns.numbers(column, |slot, number| {
            docs[slot].iter_mut().for_each(|doc| put(doc, number));
        })
    };
    numbers(CUSTOMER, |doc, number| doc.tenant_id = number)?;
    numbers(YEAR, |doc, number| doc.year = number)?;
    let mut texts = |column, put: fn(&mut DocInputBorrowed<'static>, Cow<'static, str>)| {
        columns.texts(column, |slot, text| {
            let text = |doc| put(doc, Cow::Owned(text_of(text).into_owned()));
            docs[slot].iter_mut().for_each(text);
        })
    };
    texts(CATEGORY, |doc, text| doc.category = text)?;
    texts(STATUS, |doc, text| doc.status = text)?;
    texts(TITLE, |doc, text| doc.title = text)?;
    texts(CODE, |doc, text| doc.code = text)?;
    texts(HEADING, |doc, text| doc.heading = text)?;
    texts(KEY, |doc, text| doc.key = text)?;
    let names = columns.names(of_segment)?;
    let names = if *names == **of_segment { Arc::clone(of_segment) } else { names.into() };
    let mut are_whole = true;
    columns.texts(EXTRA, |slot, row| {
        let Some(doc) = &mut docs[slot] else { return };
        doc.extra = if names.is_empty() {
            Extra::Json(Cow::Owned(text_of(row).into_owned()))
        } else {
            are_whole &= json_len(&names, row).is_some();
            Extra::Row(Row { names: Arc::clone(&names), values: Cow::Owned(row.to_vec()) })
        };
    })?;
    columns.texts(BODY, |slot, text| {
        let text = |doc: &mut DocInputBorrowed<'_>| doc.body = text_of(text).into_owned().into();
        docs[slot].iter_mut().for_each(text);
    })?;
    are_whole.then(|| docs.into_iter().flatten().collect())
}

/// The customer and the `est_doc_raw_bytes` of each document.
pub(super) fn customers_and_sizes(raw: &[u8], names: &[u8]) -> Option<Vec<(u32, usize)>> {
    let mut columns = Columns::open(raw)?;
    let mut docs = vec![(0, 64); columns.count];
    columns.numbers(CUSTOMER, |slot, number| docs[slot].0 = number)?;
    columns.numbers(YEAR, |_, _| ())?;
    for column in [CATEGORY, STATUS, TITLE, CODE, HEADING, KEY] {
        columns.texts(column, |slot, text| docs[slot].1 += text.len())?;
    }
    let (names, mut are_whole) = (columns.names(names)?, true);
    columns.texts(EXTRA, |slot, row| {
        let len = if names.is_empty() { Some(row.len()) } else { json_len(names, row) };
        are_whole &= len.is_some();
        docs[slot].1 += len.unwrap_or(0);
    })?;
    columns.texts(BODY, |slot, text| docs[slot].1 += text.len())?;
    are_whole.then_some(docs)
}

/// The customer (`tenant_id`) of a document, without reading or allocating any other field.
pub(super) fn customer(raw: &[u8], slot: usize) -> Option<u32> {
    Columns::open_at(raw, slot)?.number_at(CUSTOMER, slot)
}

/// The body of a document, without a look at what is before the bodies.
pub(super) fn body(raw: &[u8], slot: usize) -> Option<&str> {
    Columns::open_at(raw, slot)?;
    let at = u32::from_le_bytes(*raw.get(1..)?.first_chunk()?) as usize;
    std::str::from_utf8(Bytes { raw, at }.nth_text(slot)?).ok()
}

/// The string ID of a document, empty when it has none.
pub(super) fn key(raw: &[u8], slot: usize) -> Option<String> {
    let mut columns = Columns::open_at(raw, slot)?;
    if !columns.has(KEY) {
        return Some(String::new());
    }
    columns.numbers(CUSTOMER, |_, _| ())?;
    columns.numbers(YEAR, |_, _| ())?;
    for column in [CATEGORY, STATUS, TITLE, CODE, HEADING] {
        columns.texts(column, |_, _| ())?;
    }
    columns.text_at(KEY, slot).map(|key| text_of(key).into_owned())
}

pub(super) fn title_code_and_heading(raw: &[u8], slot: usize) -> Option<(&str, &str, &str)> {
    let mut columns = Columns::open_at(raw, slot)?;
    columns.numbers(CUSTOMER, |_, _| ())?;
    columns.numbers(YEAR, |_, _| ())?;
    columns.text_at(CATEGORY, slot)?;
    columns.text_at(STATUS, slot)?;
    let mut text = |column| std::str::from_utf8(columns.text_at(column, slot)?).ok();
    Some((text(TITLE)?, text(CODE)?, text(HEADING)?))
}

#[cfg(test)]
mod tests {
    use super::super::est_doc_raw_bytes;
    use super::*;

    fn borrowed(docs: &[DocInput]) -> Vec<DocInputBorrowed<'_>> {
        docs.iter().map(DocInputBorrowed::from_doc).collect()
    }

    /// The block in a segment without names, after it was checked in one that has those of the block, and of another.
    fn check(docs: &[DocInput]) -> Vec<u8> {
        let other = DocInput { extra: EXTRAS[0].to_owned(), ..DocInput::default() };
        check_in(docs, &names_of(&borrowed(docs)));
        check_in(docs, &names_of(&borrowed(&[other])));
        check_in(docs, &Arc::default())
    }

    fn check_in(docs: &[DocInput], names: &Arc<[u8]>) -> Vec<u8> {
        let mut ours = Vec::new();
        pack(&borrowed(docs), names, &mut ours);
        let raw = &ours;
        let read =
            |live: fn(usize) -> bool| documents(raw, names, live, |slot| docs[slot].id).unwrap();
        let owned = |docs: Vec<DocInputBorrowed<'_>>| -> Vec<DocInput> {
            docs.into_iter().map(DocInputBorrowed::into_owned).collect()
        };
        assert_eq!(owned(read(|_| true)), docs);
        let odd: Vec<_> = docs.iter().skip(1).step_by(2).cloned().collect();
        assert_eq!(owned(read(|slot| slot % 2 == 1)), odd);
        // Rows that were made with a look at the values.
        let mut rows = Rows::default();
        for doc in docs {
            rows.add(&Extras::read(&doc.extra));
        }
        let mut from_rows = borrowed(docs);
        for (at, doc) in from_rows.iter_mut().enumerate() {
            doc.extra = rows.get(at).unwrap_or_else(|| std::mem::take(&mut doc.extra));
            assert_eq!(doc.extra.json(), docs[at].extra);
        }
        let mut again = Vec::new();
        pack(&from_rows, names, &mut again);
        assert_eq!(owned(documents(&again, names, |_| true, |slot| docs[slot].id).unwrap()), docs);
        // A merge puts them into another block as they are, here beside one of its own.
        let mut merged = read(|_| true);
        merged.extend(read(|slot| slot == 0));
        let mut again = Vec::new();
        pack(&merged, names, &mut again);
        let all: Vec<_> = docs.iter().chain(docs.first()).cloned().collect();
        let id = |slot: usize| all[slot].id;
        assert_eq!(owned(documents(&again, names, |_| true, id).unwrap()), all);
        let sizes = customers_and_sizes(raw, names).unwrap();
        for (slot, doc) in docs.iter().enumerate() {
            assert_eq!(document(raw, names, slot, doc.id).as_ref(), Some(doc));
            assert_eq!(customer(raw, slot), Some(doc.tenant_id));
            assert_eq!(body(raw, slot), Some(doc.body.as_str()));
            assert_eq!(key(raw, slot).as_ref(), Some(&doc.key));
            assert_eq!(
                title_code_and_heading(raw, slot),
                Some((&*doc.title, &*doc.code, &*doc.heading))
            );
            assert_eq!(sizes[slot], (doc.tenant_id, est_doc_raw_bytes(doc)));
        }
        let none = docs.len();
        assert!(
            document(raw, names, none, 1).is_none()
                && customer(raw, none).is_none()
                && body(raw, none).is_none()
        );
        assert!(key(raw, none).is_none() && title_code_and_heading(raw, none).is_none());
        ours
    }

    const EXTRAS: [&str; 24] = [
        r#"{"color":"red","price":1.5,"size":"","year":2024}"#,
        "",
        r#"{"color":"é","year":-7}"#,
        r#"{"price":true}"#,
        r#"{"a":null,"color":"red","year":false}"#,
        r#"{"color":"red, "dark"","year":1}"#,
        "{}",
        r#"{"year":1,"color":"red"}"#,
        r#"{"color":"red","color":"blue"}"#,
        r#"{"color": "red"}"#,
        r#"{"color":["red","blue"],"year":1}"#,
        r#"{"more":{"color":"red"}}"#,
        r#"{"color":"red"} "#,
        r#"{"color":"red"}"#,
        r#"{"":"red"}"#,
        r#"{"":1,"color":"red"}"#,
        r#"{"year":1e400}"#,
        r#"{"year":01}"#,
        r#"{"color":"red""#,
        "red",
        r#"{"color":"red","year":2023}"#,
        r#"{"color":"red","year":2022}"#,
        r#"{"color":"blue","year":2023}"#,
        r#"{"year":2023}"#,
    ];

    #[test]
    fn documents_with_very_many_own_fields_come_back_at_once() {
        let json = |from: usize, n: usize| {
            let fields: Vec<_> = (from..from + n).map(|i| format!("\"k{i:06}\":{i}")).collect();
            format!("{{{}}}", fields.join(","))
        };
        let most = MAX_ROW_NAMES;
        for extras in [
            vec![json(0, most)],
            vec![json(0, most + 1)],
            vec![json(most, most / 2), json(0, most / 2 + 1)],
            vec![json(100_000, 100_000), json(0, 100_000)],
        ] {
            let docs: Vec<DocInput> =
                extras.into_iter().map(|extra| DocInput { extra, ..DocInput::default() }).collect();
            check(&docs);
        }
    }

    #[test]
    fn a_block_gives_back_every_document_as_it_was() {
        let doc = |n: usize, extra: &str| {
            let text =
                |is_there: bool, text: &str| if is_there { text.repeat(n) } else { String::new() };
            DocInput {
                id: n as u64 * 7,
                tenant_id: if n & 1 == 0 { 0 } else { n as u32 * 1000 },
                category: text(n & 2 > 0, "c"),
                status: text(n & 4 > 0, "active"),
                year: if n & 8 == 0 { 0 } else { 2024 },
                code: text(n & 16 > 0, "A-1"),
                title: text(n & 32 > 0, "é "),
                heading: text(n & 256 > 0, "sec "),
                body: text(n & 64 > 0, "body"),
                key: text(n & 128 > 0, "k"),
                extra: extra.to_owned(),
            }
        };
        for n in 0..512 {
            // Documents that all have the same fields, and those that have others.
            check(&vec![doc(n, ""); 8]);
            check(
                &(0..8).map(|i| doc((n + i * 37) % 512, EXTRAS[(n + i) % 24])).collect::<Vec<_>>(),
            );
        }
        for first in 0..EXTRAS.len() {
            for second in 0..EXTRAS.len() {
                let docs = [first, second, 1].map(|at| doc(255, EXTRAS[at]));
                check(&docs[..2]);
                check(&docs);
            }
        }
    }

    #[test]
    fn a_block_has_the_name_of_a_field_once() {
        let doc = |extra: &str| DocInput { extra: extra.to_owned(), ..DocInput::default() };
        let raw = check(&[doc(EXTRAS[20]), doc(EXTRAS[1]), doc(EXTRAS[22]), doc(EXTRAS[23])]);
        assert_eq!(raw.windows(5).filter(|part| part == b"color").count(), 1);
        assert_eq!(raw.windows(4).filter(|part| part == b"year").count(), 1);
    }

    #[test]
    fn a_segment_has_the_names_of_its_blocks_once() {
        let docs =
            [20, 21, 22].map(|at| DocInput { extra: EXTRAS[at].into(), ..DocInput::default() });
        let docs = borrowed(&docs);
        let (names, mut raw) = (names_of(&docs), Vec::new());
        pack(&docs, &names, &mut raw);
        assert!(!raw.windows(5).any(|part| part == b"color"));
        // Without them, or with those of others, nothing comes back as if it were right.
        let fewer =
            names_of(&borrowed(&[DocInput { extra: EXTRAS[23].into(), ..DocInput::default() }]));
        for names in [&Arc::default(), &fewer] {
            assert!(document(&raw, names, 0, 1).is_none());
            assert!(documents(&raw, names, |_| true, |_| 1).is_none());
            assert!(customers_and_sizes(&raw, names).is_none());
        }
    }

    #[test]
    fn customer_handles_edge_values_and_corrupt_blocks() {
        // Large/boundary tenant IDs (0, 127, 128, u32::MAX) plus heading flag bit on count byte.
        let docs = [
            DocInput {
                id: 1,
                tenant_id: 0,
                heading: "h".into(),
                body: "b".into(),
                ..DocInput::default()
            },
            DocInput { id: 2, tenant_id: 127, body: "b".into(), ..DocInput::default() },
            DocInput { id: 3, tenant_id: 128, body: "b".into(), ..DocInput::default() },
            DocInput { id: 4, tenant_id: u32::MAX, body: "b".into(), ..DocInput::default() },
        ];
        let mut raw = Vec::new();
        pack(&borrowed(&docs), &[], &mut raw);
        assert_ne!(raw[0] & HAS_HEADING_BIT, 0);
        for (slot, doc) in docs.iter().enumerate() {
            assert_eq!(customer(&raw, slot), Some(doc.tenant_id));
        }
        assert_eq!(customer(&raw, docs.len()), None);

        // Single-doc block (as inside `OneByOne` blocks) and all-zero-customer block (CUSTOMER bit clear).
        let zero_docs = [DocInput { id: 9, tenant_id: 0, body: "x".into(), ..DocInput::default() }];
        let mut zero_raw = Vec::new();
        pack(&borrowed(&zero_docs), &[], &mut zero_raw);
        assert_eq!(zero_raw[5] & (CUSTOMER as u8), 0);
        assert_eq!(customer(&zero_raw, 0), Some(0));
        assert_eq!(customer(&zero_raw, 1), None);

        // Empty and truncated headers.
        for len in 0..6 {
            assert_eq!(customer(&raw[..len], 0), None);
        }
        // Truncated CUSTOMER column (missing trailing varints for slots in the block).
        assert_eq!(customer(&raw[..7], 0), None);
        // Truncated multi-byte varint (continuation bit set at end of slice).
        let truncated_varint = [1u8, 0, 0, 0, 0, CUSTOMER as u8, 0x80];
        assert_eq!(customer(&truncated_varint, 0), None);
        // Overlong / overflowing 5th varint byte (> 0x0f).
        let overflow_varint = [1u8, 0, 0, 0, 0, CUSTOMER as u8, 0xff, 0xff, 0xff, 0xff, 0x10];
        assert_eq!(customer(&overflow_varint, 0), None);
    }
}

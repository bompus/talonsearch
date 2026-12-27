//! `fields.bin`, the values of the own fields of a segment. An index without such fields has no such file.
//!
//! ```text
//! "TLF1", documents, fields, parts                                         4 x u32
//! the place of each field in `disk_order`, or 65,535                       2 x u16
//! checksum of all up to the first part                                    u32
//! of each field its kind, the length of its name and its name             u8, u16, UTF-8
//! of each part its field, what it is, its checksum and its length          u16, u16, u32, u64
//! the parts, one after another
//! ```
//!
//! Every field has a column (`crate::column`) with its values, a number each. When no document has more
//! than one value, the column has one for every document, and a bit for each says whether it has one. Otherwise it
//! has the values of one document after another, and a second column says where those of each end. A
//! text is its place in the sorted list of the different texts. A field with few different values also
//! has the set of documents of each, which answers a filter or a count without the column.

use super::table::{Field, Table};
use super::{DiskOrder, FieldKind, OwnFilter};
use crate::column::{self, Column, Reader, BLOCK};
use crate::schema::IndexSchema;
use memmap2::Mmap;
use rayon::prelude::*;
use roaring::RoaringBitmap;
use rustc_hash::FxHashMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::OnceLock;

pub(crate) const FILE: &str = "fields.bin";
const MAGIC: &[u8; 4] = b"TLF1";
const HEAD: usize = 24;
const NO_FIELD: u16 = u16::MAX;
const PART: usize = 16;

/// A field with at most so many different values has a set of documents for each. A set takes about
/// two bytes for each of its documents, and answers a filter without a look at all the others.
const MOST_SETS: usize = 4096;
/// Unless so few documents share a value that the sets themselves take the most room.
const DOCS_FOR_A_SET: usize = 16;
/// So many are always worth it.
const FEW_SETS: usize = 64;

/// What a part of a field is.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
enum Is {
    /// The column of the values.
    Values = 1,
    /// The column of where the values of each document end, if any has several.
    Ends = 2,
    /// A bit for each document that says whether it has a value, if some have none and none has several.
    Present = 3,
    /// The different texts in order, and the column of where each ends.
    Texts = 4,
    TextEnds = 5,
    /// The documents of each different value, and the column of where each set ends.
    Sets = 6,
    SetEnds = 7,
    /// The column of the different values that have these sets, in order. Only for numbers.
    SetValues = 8,
}

const PARTS: usize = 9;

/// The parts of a field that are written, in the order of the file.
type Parts = Vec<(Is, Vec<u8>)>;

fn damaged(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{FILE} is damaged: {why}"))
}

/// Writes the values of all documents of a segment, which are in `tables`, in order.
pub(crate) fn write(
    dir: &Path,
    schema: &IndexSchema,
    docs: u32,
    tables: Vec<Table>,
) -> io::Result<()> {
    let kinds: Vec<FieldKind> = schema.filters.iter().map(|(_, kind)| kind).collect();
    let mut of_fields: Vec<Vec<Field>> = kinds.iter().map(|_| Vec::new()).collect();
    for table in tables {
        for (all, field) in of_fields.iter_mut().zip(table.fields) {
            all.push(field);
        }
    }
    let pack = |(&kind, tables): (&FieldKind, Vec<Field>)| pack_field(kind, docs, tables);
    let packed: Vec<io::Result<Parts>> = kinds.par_iter().zip(of_fields).map(pack).collect();
    let packed = packed.into_iter().collect::<io::Result<Vec<_>>>()?;
    let count: usize = packed.iter().map(Vec::len).sum();
    let mut head = Vec::with_capacity(HEAD + kinds.len() * 32 + count * PART);
    head.extend_from_slice(MAGIC);
    for number in [docs, kinds.len() as u32, count as u32] {
        head.extend_from_slice(&number.to_le_bytes());
    }
    for at in schema.disk_places() {
        head.extend_from_slice(&at.map_or(NO_FIELD, |at| at as u16).to_le_bytes());
    }
    head.extend_from_slice(&[0; 4]);
    for (name, kind) in schema.filters.iter() {
        let len = u16::try_from(name.len()).map_err(io::Error::other)?;
        head.push(kind as u8);
        head.extend_from_slice(&len.to_le_bytes());
        head.extend_from_slice(name.as_bytes());
    }
    for (field, parts) in (0u16..).zip(&packed) {
        for (is, bytes) in parts {
            head.extend_from_slice(&field.to_le_bytes());
            head.extend_from_slice(&(*is as u16).to_le_bytes());
            head.extend_from_slice(&crc32fast::hash(bytes).to_le_bytes());
            head.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        }
    }
    let sum = crc32fast::hash(&head);
    head[HEAD - 4..HEAD].copy_from_slice(&sum.to_le_bytes());
    let mut file = BufWriter::with_capacity(256 * 1024, File::create(dir.join(FILE))?);
    file.write_all(&head)?;
    for (_, bytes) in packed.iter().flatten() {
        file.write_all(bytes)?;
    }
    file.flush()
}

/// The different texts of all tables in order, and for each table the new place of each of its own.
fn sort_texts<'a>(tables: &'a [Field]) -> (Vec<&'a str>, Vec<Vec<u32>>) {
    let of_table = |(table, field): (usize, &'a Field)| {
        (0..field.texts.len()).map(move |at| (field.texts.text(at), table, at))
    };
    let mut all: Vec<(&str, usize, usize)> = tables.iter().enumerate().flat_map(of_table).collect();
    all.par_sort_unstable();
    let mut places: Vec<Vec<u32>> = tables.iter().map(|f| vec![0; f.texts.len()]).collect();
    let mut texts: Vec<&str> = Vec::new();
    for (text, table, at) in all {
        if texts.last() != Some(&text) {
            texts.push(text);
        }
        places[table][at] = texts.len() as u32 - 1;
    }
    (texts, places)
}

fn pack_field(kind: FieldKind, docs: u32, tables: Vec<Field>) -> io::Result<Parts> {
    let mut parts = Vec::new();
    let (texts, places) = sort_texts(&tables);
    if kind == FieldKind::Text {
        let (mut bytes, mut ends) = (Vec::new(), Vec::with_capacity(texts.len()));
        for text in &texts {
            bytes.extend_from_slice(text.as_bytes());
            ends.push(bytes.len() as f64);
        }
        parts.push((Is::Texts, bytes));
        parts.push((Is::TextEnds, column::pack(&ends)?));
    }
    drop(texts);
    let has_several =
        tables.iter().any(|field| (0..field.ends.len()).any(|place| field.of(place).len() > 1));
    let count: usize = tables.iter().map(|field| field.values.len()).sum();
    let mut values = Vec::with_capacity(if has_several { count } else { docs as usize });
    let mut ends = Vec::with_capacity(if has_several { docs as usize } else { 0 });
    let mut present = vec![0u8; (docs as usize).div_ceil(8)];
    let mut sets = Sets {
        most: (docs as usize / DOCS_FOR_A_SET).clamp(FEW_SETS, MOST_SETS),
        found: Some(FxHashMap::default()),
    };
    let mut doc = 0u32;
    for (field, places) in tables.into_iter().zip(places) {
        for place in 0..field.ends.len() {
            let start = values.len();
            if kind == FieldKind::Text {
                values.extend(field.of(place).iter().map(|&v| f64::from(places[v as usize])));
                values[start..].sort_unstable_by(f64::total_cmp);
            } else {
                values.extend_from_slice(field.of(place));
            }
            values[start..].iter().for_each(|&value| sets.add(value, doc));
            if has_several {
                ends.push(values.len() as f64);
            } else if values.len() == start {
                values.push(f64::NAN);
            } else {
                present[doc as usize / 8] |= 1 << (doc % 8);
            }
            doc += 1;
        }
    }
    if doc != docs {
        return Err(io::Error::other("own fields of other documents than those of the segment"));
    }
    if has_several {
        parts.push((Is::Ends, column::pack(&ends)?));
    } else if count < docs as usize {
        // What is missing takes a value of its block, so that it needs no room there.
        for block in values.chunks_mut(BLOCK) {
            let known = block.iter().copied().find(|value| !value.is_nan()).unwrap_or(0.0);
            block.iter_mut().filter(|value| value.is_nan()).for_each(|value| *value = known);
        }
        parts.push((Is::Present, present));
    }
    parts.push((Is::Values, column::pack(&values)?));
    if let Some(found) = sets.finish() {
        let (mut bytes, mut ends) = (Vec::new(), Vec::with_capacity(found.len()));
        let numbers: Vec<f64> = found.iter().map(|(value, _)| *value).collect();
        for (_, docs) in found {
            let mut docs = RoaringBitmap::from_sorted_iter(docs).map_err(io::Error::other)?;
            bytes.extend_from_slice(&to_bytes(&mut docs)?);
            ends.push(bytes.len() as f64);
        }
        parts.push((Is::Sets, bytes));
        parts.push((Is::SetEnds, column::pack(&ends)?));
        if kind != FieldKind::Text {
            parts.push((Is::SetValues, column::pack(&numbers)?));
        }
    }
    Ok(parts)
}

/// The documents of each different value, or `None` once there are more than `most`.
struct Sets {
    most: usize,
    found: Option<FxHashMap<u64, Vec<u32>>>,
}

impl Sets {
    fn add(&mut self, value: f64, doc: u32) {
        let Some(sets) = &mut self.found else { return };
        sets.entry(value.to_bits()).or_default().push(doc);
        if sets.len() > self.most {
            self.found = None;
        }
    }

    /// In the order of the values.
    fn finish(self) -> Option<Vec<(f64, Vec<u32>)>> {
        let sets = self.found?.into_iter().map(|(value, docs)| (f64::from_bits(value), docs));
        let mut sets: Vec<_> = sets.collect();
        sets.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        Some(sets)
    }
}

fn to_bytes(docs: &mut RoaringBitmap) -> io::Result<Vec<u8>> {
    docs.optimize();
    let mut bytes = Vec::with_capacity(docs.serialized_size());
    docs.serialize_into(&mut bytes)?;
    Ok(bytes)
}

/// A part of the file, and its checksum.
#[derive(Clone)]
struct Part {
    at: Range<usize>,
    sum: u32,
}

/// The opened file of a segment.
pub(crate) struct OwnFile {
    map: Mmap,
    docs: u32,
    pub(super) order: DiskOrder,
    kinds: Vec<u8>,
    names: Vec<String>,
    /// The parts of each field, by what they are.
    parts: Vec<[Option<Part>; PARTS]>,
    /// Why the bytes of each field are not as they were written. Found out when it is first used.
    damage: Vec<OnceLock<Option<String>>>,
}

impl OwnFile {
    pub(crate) fn open(dir: &Path, fields: usize, docs: u32) -> io::Result<Self> {
        let file = File::open(dir.join(FILE))
            .map_err(|e| io::Error::new(e.kind(), format!("{FILE}: {e}")))?;
        #[expect(unsafe_code, reason = "read-only mmap of an immutable segment file")]
        let map = unsafe { Mmap::map(&file)? };
        let number = |at: usize| {
            let bytes = map.get(at..at + 4).ok_or_else(|| damaged("it is too short"))?;
            io::Result::Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
        };
        if map.get(..4) != Some(MAGIC) {
            return Err(damaged("it begins with other bytes"));
        }
        let (has_docs, has_fields, count) = (number(4)?, number(8)?, number(12)? as usize);
        // Up to its end the head is not known to be right yet, so any length can be wrong.
        let short = || damaged("it is too short");
        let (mut kinds, mut names, mut kinds_end) = (Vec::new(), Vec::new(), HEAD);
        for _ in 0..has_fields {
            let field = map.get(kinds_end..).and_then(|rest| rest.first_chunk::<3>());
            let [kind, len @ ..] = *field.ok_or_else(short)?;
            let name = kinds_end + 3..kinds_end + 3 + usize::from(u16::from_le_bytes(len));
            kinds_end = name.end;
            kinds.push(kind);
            names.push(String::from_utf8_lossy(map.get(name).ok_or_else(short)?).into_owned());
        }
        let head = map.get(..kinds_end + count * PART).ok_or_else(short)?;
        let mut sum = crc32fast::Hasher::new();
        for bytes in [&head[..HEAD - 4], &[0; 4], &head[HEAD..]] {
            sum.update(bytes);
        }
        if sum.finalize() != number(HEAD - 4)? {
            return Err(damaged("its head has changed"));
        }
        if has_docs != docs || has_fields as usize != fields {
            return Err(damaged("it belongs to another segment"));
        }
        let mut parts = vec![[const { None }; PARTS]; fields];
        let mut at = head.len();
        for part in head[kinds_end..].as_chunks::<PART>().0 {
            let short = |at: usize| usize::from(u16::from_le_bytes([part[at], part[at + 1]]));
            let len = u64::from_le_bytes(part[8..].try_into().unwrap()) as usize;
            let end = at.checked_add(len).filter(|&end| end <= map.len());
            let end = end.ok_or_else(|| damaged("it is too short"))?;
            let sum = u32::from_le_bytes(part[4..8].try_into().unwrap());
            // One that a later version adds is passed over.
            if let Some(slot) = parts.get_mut(short(0)).and_then(|f| f.get_mut(short(2))) {
                *slot = Some(Part { at: at..end, sum });
            }
            at = end;
        }
        if at != map.len() {
            return Err(damaged("it is too long"));
        }
        let damage = kinds.iter().map(|_| OnceLock::new()).collect();
        let order = [16, 18].map(|at| {
            let at = u16::from_le_bytes([head[at], head[at + 1]]);
            (at != NO_FIELD).then_some(usize::from(at))
        });
        Ok(Self { map, docs, order, kinds, names, parts, damage })
    }

    /// Reads all of it, to know whether it is as it was written.
    pub(crate) fn check(&self) -> io::Result<()> {
        (0..self.kinds.len()).try_for_each(|field| self.checked(field).map(drop))
    }

    /// Why a field cannot be used. The first call reads all of its bytes.
    fn damage(&self, at: usize) -> Option<&str> {
        let why = || {
            let e = self.checked(at).err()?;
            let why = format!("field `{}`: {e}", self.names[at]);
            crate::log!("talonsearch: {why}");
            Some(why)
        };
        self.damage.get(at)?.get_or_init(why).as_deref()
    }

    /// A field, or `None` when its bytes have changed.
    pub(crate) fn field(&self, at: usize) -> Option<OwnColumn<'_>> {
        if self.damage(at).is_some() {
            return None;
        }
        self.view(at)
    }

    fn place_of(&self, (name, kind): (&str, FieldKind)) -> Option<usize> {
        let mut fields = self.names.iter().zip(&self.kinds);
        fields.position(|(own, of)| own == name && *of == kind as u8)
    }

    /// For whatever needs the values of a field: without them, a filter would find nothing. An index
    /// without such a field has nothing to read.
    pub(crate) fn check_field(&self, field: (&str, FieldKind)) -> io::Result<()> {
        let damage = self.place_of(field).and_then(|at| self.damage(at));
        damage.map_or(Ok(()), |why| Err(io::Error::new(io::ErrorKind::InvalidData, why)))
    }

    /// The field of a condition, by its name and kind.
    pub(super) fn column_of(&self, filter: &OwnFilter) -> Option<OwnColumn<'_>> {
        self.field(self.place_of(filter.field())?)
    }

    fn part(&self, field: usize, is: Is) -> Option<&[u8]> {
        self.parts[field][is as usize].as_ref().map(|part| &self.map[part.at.clone()])
    }

    fn view(&self, field: usize) -> Option<OwnColumn<'_>> {
        let part = |is| self.part(field, is);
        // `Some(None)` when it is not there.
        let column = |is| part(is).map_or(Some(None), |bytes| Column::opened(bytes).map(Some));
        Some(OwnColumn {
            docs: self.docs,
            kind: *self.kinds.get(field)?,
            values: column(Is::Values)??,
            ends: column(Is::Ends)?,
            present: part(Is::Present),
            texts: part(Is::Texts).unwrap_or_default(),
            text_ends: column(Is::TextEnds)?,
            sets: part(Is::Sets).unwrap_or_default(),
            set_ends: column(Is::SetEnds)?,
            set_values: column(Is::SetValues)?,
        })
    }

    /// Reads a field and looks whether its parts are whole and fit each other.
    fn checked(&self, field: usize) -> io::Result<()> {
        for part in self.parts[field].iter().flatten() {
            if crc32fast::hash(&self.map[part.at.clone()]) != part.sum {
                return Err(damaged("the values of a field have changed"));
            }
        }
        for is in [Is::Values, Is::Ends, Is::TextEnds, Is::SetEnds, Is::SetValues] {
            self.part(field, is).map(Column::open).transpose()?;
        }
        let view = self.view(field).filter(OwnColumn::fits);
        view.map(drop).ok_or_else(|| damaged("the parts of a field do not fit each other"))
    }
}

/// The values of one field in a segment.
#[derive(Clone, Copy)]
pub(crate) struct OwnColumn<'a> {
    pub(super) docs: u32,
    kind: u8,
    pub(super) values: Column<'a>,
    pub(super) ends: Option<Column<'a>>,
    present: Option<&'a [u8]>,
    texts: &'a [u8],
    text_ends: Option<Column<'a>>,
    sets: &'a [u8],
    set_ends: Option<Column<'a>>,
    set_values: Option<Column<'a>>,
}

/// Where a part begins and ends, of several that follow each other.
fn part_of(ends: Column<'_>, at: usize) -> Range<usize> {
    let start = at.checked_sub(1).map_or(0.0, |before| ends.get(before));
    start as usize..ends.get(at) as usize
}

/// Whether ends rise, block by block, up to `last`.
fn rises_to(ends: Column<'_>, last: usize) -> bool {
    let mut before = 0.0;
    let rises = (0..ends.block_count()).all(|block| {
        let (least, most) = ends.bounds(block);
        let rises = before <= least && least <= most;
        before = most;
        rises
    });
    rises && before as usize == last
}

impl<'a> OwnColumn<'a> {
    fn fits(&self) -> bool {
        let values = self.values.len();
        let docs = self.docs as usize;
        let has_places = |count: usize| {
            let mut blocks = (0..self.values.block_count()).map(|block| self.values.bounds(block));
            blocks.all(|(least, most)| least >= 0.0 && most < count.max(1) as f64)
        };
        let is_text = self.kind == FieldKind::Text as u8;
        self.ends.map_or(values == docs, |ends| ends.len() == docs && rises_to(ends, values))
            && self.present.is_none_or(|bits| bits.len() == docs.div_ceil(8))
            && self.text_ends.is_some() == is_text
            && self
                .text_ends
                .is_none_or(|ends| rises_to(ends, self.texts.len()) && has_places(ends.len()))
            && self.set_ends.is_none_or(|ends| {
                rises_to(ends, self.sets.len())
                    && self.text_ends.or(self.set_values).is_some_and(|of| of.len() == ends.len())
            })
    }

    pub(super) fn kind(&self) -> FieldKind {
        let known = FieldKind::ALL.iter().find(|(_, kind)| *kind as u8 == self.kind);
        known.map_or(FieldKind::Number, |(_, kind)| *kind)
    }

    /// How many different texts there are, in a field of texts.
    pub(super) fn text_count(&self) -> Option<usize> {
        self.text_ends.map(|ends| ends.len())
    }

    /// The bytes of the text at a place in the sorted list.
    pub(super) fn text(&self, at: usize) -> &'a [u8] {
        let ends = self.text_ends.filter(|ends| at < ends.len());
        ends.and_then(|ends| self.texts.get(part_of(ends, at))).unwrap_or_default()
    }

    /// The place of a text, if a document has it.
    pub(super) fn find_text(&self, text: &str) -> Option<usize> {
        let (mut from, mut to) = (0, self.text_ends?.len());
        while from < to {
            let middle = from.midpoint(to);
            match self.text(middle).cmp(text.as_bytes()) {
                std::cmp::Ordering::Less => from = middle + 1,
                std::cmp::Ordering::Greater => to = middle,
                std::cmp::Ordering::Equal => return Some(middle),
            }
        }
        None
    }

    /// The bits of the documents that have a value, unless all have one or `ends` says it.
    pub(super) const fn present(&self) -> Option<&'a [u8]> {
        self.present
    }

    fn has_value(&self, doc: usize) -> bool {
        self.present.is_none_or(|bits| bits[doc / 8] >> (doc % 8) & 1 == 1)
    }

    pub(super) const fn has_sets(&self) -> bool {
        self.set_ends.is_some()
    }

    /// The documents of each value that is from `from` up to and including `to`, one set after another.
    pub(super) fn sets(&self, from: f64, to: f64) -> impl Iterator<Item = RoaringBitmap> + 'a {
        let (ends, values, bytes) = (self.set_ends, self.set_values, self.sets);
        let count = ends.map_or(0, |ends| ends.len());
        let value = move |at: usize| values.map_or(at as f64, |values| values.get(at));
        let is_before = |bound: &dyn Fn(f64) -> bool| {
            let (mut first, mut last) = (0, count);
            while first < last {
                let middle = first.midpoint(last);
                if bound(value(middle)) {
                    first = middle + 1;
                } else {
                    last = middle;
                }
            }
            first
        };
        let range = is_before(&|value| value < from)..is_before(&|value| value <= to);
        range.filter_map(move |at| Some(read_set(bytes.get(part_of(ends?, at))?)))
    }

    pub(super) fn reader(&self) -> DocReader<'a> {
        DocReader {
            column: *self,
            values: Reader::new(self.values),
            ends: self.ends.map(Reader::new),
            of_doc: Vec::new(),
        }
    }

    /// The first and the last value of a document, if it has one.
    pub(super) fn first_and_last(&self, doc: u32) -> Option<(f64, f64)> {
        let doc = doc as usize;
        if let Some(ends) = self.ends {
            let of_doc = part_of(ends, doc);
            return (!of_doc.is_empty())
                .then(|| (self.values.get(of_doc.start), self.values.get(of_doc.end - 1)));
        }
        self.has_value(doc).then(|| (self.values.get(doc), self.values.get(doc)))
    }
}

/// The checksum of the field was right, so these are the bytes that were written.
fn read_set(bytes: &[u8]) -> RoaringBitmap {
    RoaringBitmap::deserialize_from(bytes).unwrap_or_default()
}

/// Reads the values of documents that are mostly close to each other.
pub(super) struct DocReader<'a> {
    column: OwnColumn<'a>,
    values: Reader<'a>,
    ends: Option<Reader<'a>>,
    of_doc: Vec<f64>,
}

impl DocReader<'_> {
    pub(super) fn read(&mut self, doc: u32) -> &[f64] {
        self.of_doc.clear();
        let doc = doc as usize;
        if let Some(ends) = &mut self.ends {
            let start = doc.checked_sub(1).map_or(0.0, |before| ends.get(before)) as usize;
            let end = ends.get(doc) as usize;
            self.of_doc.extend((start..end).map(|at| self.values.get(at)));
        } else if self.column.has_value(doc) {
            self.of_doc.push(self.values.get(doc));
        }
        &self.of_doc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KINDS: [(&str, FieldKind); 5] = [
        ("one", FieldKind::Text),
        ("several", FieldKind::Text),
        ("few", FieldKind::Number),
        ("many", FieldKind::Number),
        ("none", FieldKind::Date),
    ];

    const THREADS: usize = 12;

    /// The file of 300 documents, as bytes.
    fn written(dir: &Path) -> Vec<u8> {
        let schema = IndexSchema { filters: KINDS.into(), ..IndexSchema::default() };
        let mut tables = [Table::default(), Table::default()];
        for doc in 0..300 {
            let tag = doc % 5;
            let one = if doc % 7 == 0 { "null".into() } else { format!("\"text {doc}\"") };
            let extra = format!(
                r#"{{"one": {one}, "several": ["a{tag}", "b"], "few": {tag}, "many": {}}}"#,
                f64::from(doc) / 8.0
            );
            tables[usize::from(doc > 170)].push(&schema, &extra).unwrap();
        }
        write(dir, &schema, 300, tables.into()).unwrap();
        std::fs::read(dir.join(FILE)).unwrap()
    }

    #[test]
    fn every_wrong_byte_is_noticed_and_the_other_fields_stay() {
        let dir = std::env::temp_dir().join(format!("talon_own_file_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let right = written(&dir);
        let open = |bytes: &[u8]| {
            std::fs::write(dir.join(FILE), bytes).unwrap();
            OwnFile::open(&dir, KINDS.len(), 300)
        };
        let file = open(&right).unwrap();
        file.check().unwrap();
        let several = file.field(1).unwrap();
        assert_eq!(several.find_text("b"), Some(5));
        assert_eq!(several.reader().read(7), [2.0, 5.0]);
        assert_eq!(file.field(0).unwrap().reader().read(7), [0.0; 0]);
        assert_eq!(file.field(2).unwrap().sets(1.0, 2.0).map(|docs| docs.len()).sum::<u64>(), 120);
        assert_eq!(file.field(3).unwrap().first_and_last(9), Some((1.125, 1.125)));
        assert_eq!(file.field(4).unwrap().first_and_last(9), None);
        drop(file);
        let try_from = &|first: usize| {
            let dir = dir.join(first.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            let open = |bytes: &[u8]| {
                std::fs::write(dir.join(FILE), bytes).unwrap();
                OwnFile::open(&dir, KINDS.len(), 300)
            };
            for at in (first..right.len()).step_by(THREADS) {
                assert!(open(&right[..at]).is_err(), "{at} bytes");
                let mut bytes = right.clone();
                bytes[at] ^= 1 << (at % 8);
                // A wrong head keeps the segment from being opened.
                let Ok(file) = open(&bytes) else { continue };
                file.check().unwrap_err();
                let whole = (0..KINDS.len()).filter(|&field| file.field(field).is_some()).count();
                assert_eq!(whole, KINDS.len() - 1, "at {at}");
            }
        };
        std::thread::scope(|threads| {
            for first in 0..THREADS {
                threads.spawn(move || try_from(first));
            }
        });
        assert!(open(&[&right[..], &[0]].concat()).is_err());
        assert!(open(&right).is_ok() && OwnFile::open(&dir, KINDS.len(), 299).is_err());
        assert!(OwnFile::open(&dir, 4, 300).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

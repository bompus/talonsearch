//! `fields.bin`, the values of the own fields of a segment. An index without such fields has no such file.
//!
//! ```text
//! "TLF1", documents, fields, parts                                         4 x u32
//! the places of the fields that order the disk, or 65,535                2 x u16
//! of each field its kind, the length of its name and its name             u8, u16, UTF-8
//! of each part its field, what it is and its length                        u16, u16, u64
//! the parts, one after another
//! ```
//!
//! Every field has a column (`crate::column`) with its values, a number each. When no document has more
//! than one value, the column has one for every document, and a bit for each says whether it has one. Otherwise it
//! has the values of one document after another, and a second column says where those of each end. A
//! text is its place in the sorted list of the different texts. A field with few different values also
//! has the set of documents of each, which answers a filter or a count without the column.

use super::order::ranks_of;
use super::table::{Field, Table};
use super::{DiskOrder, FieldKind};
use crate::analyzer::lowercase;
use crate::checked::{Checked, Damaged};
use crate::column::{self, Column, Reader, BLOCK};
use crate::schema::IndexSchema;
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
const HEAD: usize = 20;
const NO_FIELD: u16 = u16::MAX;
const PART: usize = 12;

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
    /// A bit for each document that says whether it has a value, if some have none or some have several.
    Present = 3,
    /// The different texts in order, and the column of where each ends.
    Texts = 4,
    TextEnds = 5,
    /// The documents of each different value, and the column of where each set ends.
    Sets = 6,
    SetEnds = 7,
    /// The column of the different values that have these sets, in order. Only for numbers.
    SetValues = 8,
    /// The column of the place of each text in the alphabet, without regard to capitals and accents, if
    /// that is not the order of `Texts`. Texts that differ only in these have the same.
    Ranks = 9,
}

const PARTS: usize = 10;

/// The parts of a field that are written, in the order of the file.
type Parts = Vec<(Is, Vec<u8>)>;

/// Writes the values of all documents of a segment, which are in `tables`, in order.
pub(crate) fn write(
    dir: &Path,
    schema: &IndexSchema,
    docs: u32,
    tables: Vec<Table>,
) -> io::Result<()> {
    let kinds: Vec<FieldKind> = schema.fields.own.iter().map(|(_, kind)| kind).collect();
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
    for at in schema.fields.disk_places() {
        head.extend_from_slice(&at.map_or(NO_FIELD, |at| at as u16).to_le_bytes());
    }
    for (name, kind) in schema.fields.own.iter() {
        let len = u16::try_from(name.len()).map_err(io::Error::other)?;
        head.push(kind as u8);
        head.extend_from_slice(&len.to_le_bytes());
        head.extend_from_slice(name.as_bytes());
    }
    for (field, parts) in (0u16..).zip(&packed) {
        for (is, bytes) in parts {
            head.extend_from_slice(&field.to_le_bytes());
            head.extend_from_slice(&(*is as u16).to_le_bytes());
            head.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        }
    }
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
        let lower: Vec<String> = texts.par_iter().map(|text| lowercase(text)).collect();
        if !lower.is_sorted_by(|a, b| a < b) {
            parts
                .push((Is::Ranks, column::pack(&ranks_of(&lower, |texts| texts.sort_unstable()))?));
        }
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
            if values.len() > start {
                present[doc as usize / 8] |= 1 << (doc % 8);
            } else if !has_several {
                values.push(f64::NAN);
            }
            if has_several {
                ends.push(values.len() as f64);
            }
            doc += 1;
        }
    }
    if doc != docs {
        return Err(io::Error::other("own fields of other documents than those of the segment"));
    }
    if has_several {
        parts.push((Is::Ends, column::pack(&ends)?));
        parts.push((Is::Present, present));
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

/// The opened file of a segment.
pub(crate) struct OwnFile {
    file: Checked,
    docs: u32,
    pub(super) order: DiskOrder,
    kinds: Vec<u8>,
    names: Vec<String>,
    /// Where the parts of each field are, by what they are.
    parts: Vec<[Option<Range<usize>>; PARTS]>,
    /// Which fields were read before, so that their bytes are known to be right.
    is_right: Vec<OnceLock<()>>,
}

impl OwnFile {
    pub(crate) fn open(file: Checked, fields: usize, docs: u32) -> Result<Self, Damaged> {
        let head = file.try_slice(0, HEAD)?;
        let number = |at: usize| u32::from_le_bytes(head[at..at + 4].try_into().unwrap());
        if head[..4] != *MAGIC || number(4) != docs || number(8) as usize != fields {
            return Err(file.why("it belongs to another segment"));
        }
        let order = [16, 18].map(|at| {
            let at = u16::from_le_bytes([head[at], head[at + 1]]);
            (at != NO_FIELD).then_some(usize::from(at))
        });
        let (mut kinds, mut names, mut end) = (Vec::new(), Vec::new(), HEAD);
        for _ in 0..fields {
            let field = file.try_slice(end, 3)?;
            let name = usize::from(u16::from_le_bytes([field[1], field[2]]));
            kinds.push(field[0]);
            names.push(String::from_utf8_lossy(file.try_slice(end + 3, name)?).into_owned());
            end += 3 + name;
        }
        let list = file.try_slice(end, number(12) as usize * PART)?;
        let mut parts = vec![[const { None }; PARTS]; fields];
        let mut at = end + list.len();
        for part in list.as_chunks::<PART>().0 {
            let short = |at: usize| usize::from(u16::from_le_bytes([part[at], part[at + 1]]));
            let end = at + u64::from_le_bytes(part[4..].try_into().unwrap()) as usize;
            // One that a later version adds is passed over.
            if let Some(slot) = parts.get_mut(short(0)).and_then(|f| f.get_mut(short(2))) {
                *slot = Some(at..end);
            }
            at = end;
        }
        let is_right = kinds.iter().map(|_| OnceLock::new()).collect();
        Ok(Self { file, docs, order, kinds, names, parts, is_right })
    }

    /// Reads all of it, to know whether it is as it was written.
    pub(crate) fn check(&self) -> Result<(), Damaged> {
        self.file.all().map(drop)
    }

    fn place_of(&self, (name, kind): (&str, FieldKind)) -> Option<usize> {
        let mut fields = self.names.iter().zip(&self.kinds);
        fields.position(|(own, of)| own == name && *of == kind as u8)
    }

    /// A field. The first call reads all of its bytes, and ends the request when they have changed.
    pub(crate) fn field(&self, at: usize) -> Option<OwnColumn<'_>> {
        self.is_right.get(at)?.get_or_init(|| {
            for part in self.parts[at].iter().flatten() {
                self.file.slice(part.start, part.len());
            }
        });
        let part = |is: Is| self.parts[at][is as usize].clone().map(|at| &self.file.raw()[at]);
        let column = |is| part(is).and_then(Column::open);
        Some(OwnColumn {
            docs: self.docs,
            kind: self.kinds[at],
            values: column(Is::Values)?,
            ends: column(Is::Ends),
            present: part(Is::Present),
            texts: part(Is::Texts).unwrap_or_default(),
            text_ends: column(Is::TextEnds),
            sets: part(Is::Sets).unwrap_or_default(),
            set_ends: column(Is::SetEnds),
            set_values: column(Is::SetValues),
            ranks: column(Is::Ranks),
        })
    }

    /// Whether a document has more than one value in a field, or there is no such field.
    pub(crate) fn has_several(&self, field: (&str, FieldKind)) -> bool {
        self.place_of(field).is_none_or(|at| self.parts[at][Is::Ends as usize].is_some())
    }

    /// The field with a name and a kind.
    pub(super) fn column_of(&self, field: (&str, FieldKind)) -> Option<OwnColumn<'_>> {
        self.field(self.place_of(field)?)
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
    ranks: Option<Column<'a>>,
}

/// Where a part begins and ends, of several that follow each other.
fn part_of(ends: Column<'_>, at: usize) -> Range<usize> {
    let start = at.checked_sub(1).map_or(0.0, |before| ends.get(before));
    start as usize..ends.get(at) as usize
}

impl<'a> OwnColumn<'a> {
    pub(super) fn kind(&self) -> FieldKind {
        let known = FieldKind::ALL.into_iter().find(|kind| *kind as u8 == self.kind);
        known.unwrap_or(FieldKind::Number)
    }

    /// How many different texts there are, in a field of texts.
    pub(super) fn text_count(&self) -> Option<usize> {
        self.text_ends.map(|ends| ends.len())
    }

    pub(super) const fn ranks(&self) -> Option<Column<'a>> {
        self.ranks
    }

    /// The documents that have a value, unless all have one.
    pub(super) fn present_docs(&self) -> Option<RoaringBitmap> {
        self.present.map(|bits| RoaringBitmap::from_lsb0_bytes(0, bits))
    }

    /// Calls `each` with every value that has a stored set and the bytes of it, in order or from the last
    /// one on, until it says `false`.
    pub(super) fn for_each_set_until(
        &self,
        backwards: bool,
        mut each: impl FnMut(f64, &'a [u8]) -> bool,
    ) {
        let count = self.set_count().unwrap_or(0);
        for n in 0..count {
            let at = if backwards { count - 1 - n } else { n };
            let value = self.set_values.map_or(at as f64, |values| values.get(at));
            let set = self.set_ends.and_then(|ends| self.sets.get(part_of(ends, at)));
            if !each(value, set.unwrap_or_default()) {
                return;
            }
        }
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

    /// The bits of the documents that have a value, unless all have one.
    pub(super) const fn present(&self) -> Option<&'a [u8]> {
        self.present
    }

    /// Those of the documents of one block.
    pub(super) fn present_in(&self, block: usize) -> u128 {
        let Some(bits) = self.present else {
            return u128::MAX;
        };
        let mut bytes = [0; BLOCK / 8];
        let of_block = bits.get(block * bytes.len()..).unwrap_or_default();
        let len = of_block.len().min(bytes.len());
        bytes[..len].copy_from_slice(&of_block[..len]);
        u128::from_le_bytes(bytes)
    }

    fn has_value(&self, doc: usize) -> bool {
        self.present.is_none_or(|bits| bits[doc / 8] >> (doc % 8) & 1 == 1)
    }

    pub(super) const fn has_sets(&self) -> bool {
        self.set_ends.is_some()
    }

    pub(super) fn set_count(&self) -> Option<usize> {
        self.set_ends.map(|ends| ends.len())
    }

    /// Calls `each` with every value that has a stored set of documents, in order, and the bytes of it.
    pub(super) fn for_each_set(&self, mut each: impl FnMut(f64, &'a [u8])) {
        for at in 0..self.set_count().unwrap_or(0) {
            let set = self.set_ends.and_then(|ends| self.sets.get(part_of(ends, at)));
            let value = self.set_values.map_or(at as f64, |values| values.get(at));
            each(value, set.unwrap_or_default());
        }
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

/// The bytes of the field were right, so these are the bytes that were written.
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
    use crate::fields::FieldList;

    const KINDS: [(&str, &str); 5] = [
        ("one", "filter"),
        ("several", "filter"),
        ("few", "number"),
        ("many", "number"),
        ("none", "date"),
    ];

    /// The file of 300 documents.
    fn written(dir: &Path) -> OwnFile {
        let schema =
            IndexSchema { fields: FieldList::new(KINDS).unwrap(), ..IndexSchema::default() };
        let mut tables = [Table::default(), Table::default()];
        for doc in 0..300 {
            let tag = doc % 5;
            let one = if doc % 7 == 0 { "null".into() } else { format!("\"text {doc}\"") };
            let extra = format!(
                r#"{{"one": {one}, "several": ["a{tag}", "b"], "few": {tag}, "many": {}}}"#,
                f64::from(doc) / 8.0
            );
            tables[usize::from(doc > 170)].push(&schema, [""; 3], &extra).unwrap();
        }
        write(dir, &schema, 300, tables.into()).unwrap();
        OwnFile::open(Checked::unchecked(&dir.join(FILE)).unwrap(), KINDS.len(), 300).unwrap()
    }

    #[test]
    fn reads_what_was_written() {
        let dir = std::env::temp_dir().join(format!("talon_own_file_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = written(&dir);
        let several = file.field(1).unwrap();
        assert_eq!(several.find_text("b"), Some(5));
        assert_eq!(several.reader().read(7), [2.0, 5.0]);
        assert_eq!(file.field(0).unwrap().reader().read(7), [0.0; 0]);
        assert_eq!(file.field(2).unwrap().sets(1.0, 2.0).map(|docs| docs.len()).sum::<u64>(), 120);
        assert_eq!(file.field(3).unwrap().first_and_last(9), Some((1.125, 1.125)));
        assert_eq!(file.field(4).unwrap().first_and_last(9), None);
        let other = |fields, docs| {
            OwnFile::open(Checked::unchecked(&dir.join(FILE)).unwrap(), fields, docs)
        };
        assert!(other(KINDS.len(), 299).is_err() && other(4, 300).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

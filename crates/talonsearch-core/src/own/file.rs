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
use super::values::number_key;
use super::{DiskOrder, FieldKind};
use crate::analyzer::lowercase;
use crate::checked::{Checked, Damaged};
use crate::column::{self, Column, Reader, BLOCK};
use crate::keyed::KeyedMap;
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

/// Where a segment gets its values from.
#[derive(Clone, Copy)]
pub(crate) enum Source<'a> {
    Table(&'a Table),
    Segment(&'a OwnFile),
}

/// Where each document of a new segment is, in order: a source and a place there.
pub(crate) type Places<'a> = &'a (dyn Fn() -> Box<dyn Iterator<Item = (usize, u32)> + 'a> + Sync);

/// The values of one field in a source.
enum Values<'a> {
    Table(&'a Field),
    Column(Box<(OwnColumn<'a>, DocReader<'a>)>),
}

impl<'a> Values<'a> {
    /// `None` for a table without documents.
    fn of(source: Source<'a>, at: usize) -> Option<Self> {
        match source {
            Source::Table(table) => table.fields.get(at).map(Self::Table),
            Source::Segment(own) => {
                let column = own.field(at)?;
                Some(Self::Column(Box::new((column, column.reader()))))
            }
        }
    }

    fn text_count(&self) -> usize {
        match self {
            Self::Table(field) => field.texts.len(),
            Self::Column(of) => of.0.text_count().unwrap_or(0),
        }
    }

    fn text(&self, at: usize) -> &str {
        match self {
            Self::Table(field) => field.texts.text(at),
            Self::Column(of) => std::str::from_utf8(of.0.text(at)).unwrap_or_default(),
        }
    }

    fn read(&mut self, place: u32) -> &[f64] {
        match self {
            Self::Table(field) => field.of(place as usize),
            Self::Column(of) => of.1.read(place),
        }
    }
}

/// Writes the values of all documents of a segment.
pub(crate) fn write(
    dir: &Path,
    schema: &IndexSchema,
    docs: u32,
    sources: &[Source<'_>],
    places: Places<'_>,
) -> io::Result<()> {
    let kinds: Vec<FieldKind> = schema.fields.own.iter().map(|(_, kind)| kind).collect();
    // A merge can take only part of a segment. Count once for all its fields.
    let mut taken = vec![0; sources.len()];
    if matches!(sources.first(), Some(Source::Segment(_))) {
        for (source, _) in places() {
            taken[source] += 1;
        }
    }
    let pack = |(at, &kind): (usize, &FieldKind)| {
        let sources = sources.iter().map(|&source| Values::of(source, at)).collect();
        pack_field(kind, docs, sources, &taken, places)
    };
    let packed: Vec<io::Result<Parts>> = kinds.par_iter().enumerate().map(pack).collect();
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

/// New numbers of texts. For a partial segment even the marks must fit the part we take.
enum TextPlaces {
    Whole(Vec<u32>),
    Part(FxHashMap<u32, u32>),
}

impl TextPlaces {
    fn new(source: Option<&Values<'_>>, taken: u32) -> Self {
        match source {
            Some(Values::Column(column)) if taken < column.0.docs => {
                Self::Part(FxHashMap::default())
            }
            _ => Self::Whole(vec![u32::MAX; source.map_or(0, Values::text_count)]),
        }
    }

    fn set(&mut self, at: u32, place: u32) {
        match self {
            Self::Whole(places) => places[at as usize] = place,
            Self::Part(places) => {
                places.insert(at, place);
            }
        }
    }

    fn get(&self, at: u32) -> u32 {
        match self {
            Self::Whole(places) => places[at as usize],
            Self::Part(places) => places[&at],
        }
    }
}

/// Sorts the texts that the documents use and gives each its new number.
fn sort_texts<'a>(sources: &'a [Option<Values<'_>>], used: &mut [TextPlaces]) -> Vec<&'a str> {
    let mut all: Vec<(&str, u32, u32)> = Vec::new();
    for (from, (source, used)) in sources.iter().zip(used.iter()).enumerate() {
        let Some(source) = source else { continue };
        let add = |at: u32| (source.text(at as usize), from as u32, at);
        match used {
            TextPlaces::Whole(places) => all.extend(
                places
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| **p != u32::MAX)
                    .map(|(at, _)| add(at as u32)),
            ),
            TextPlaces::Part(places) => all.extend(places.keys().copied().map(add)),
        }
    }
    all.par_sort_unstable();
    let mut texts: Vec<&str> = Vec::new();
    for (text, source, at) in all {
        if texts.last() != Some(&text) {
            texts.push(text);
        }
        used[source as usize].set(at, texts.len() as u32 - 1);
    }
    texts
}

fn pack_field(
    kind: FieldKind,
    docs: u32,
    mut sources: Vec<Option<Values<'_>>>,
    taken: &[u32],
    places: Places<'_>,
) -> io::Result<Parts> {
    let is_text = kind == FieldKind::Text;
    let mut values: Vec<f64> = Vec::with_capacity(docs as usize);
    let mut ends: Vec<u32> = Vec::with_capacity(docs as usize);
    let mut used: Vec<_> =
        sources.iter().zip(taken).map(|(source, &n)| TextPlaces::new(source.as_ref(), n)).collect();
    let mut has_several = false;
    for (source, place) in places() {
        let Some(from) = sources.get_mut(source).and_then(Option::as_mut) else {
            return Err(io::Error::other("a document without own fields"));
        };
        let of_doc = from.read(place);
        if is_text {
            for &at in of_doc {
                used[source].set(at as u32, 0);
            }
        }
        has_several |= of_doc.len() > 1;
        values.extend_from_slice(of_doc);
        ends.push(u32::try_from(values.len()).map_err(io::Error::other)?);
    }
    let mut parts = Vec::new();
    let texts = sort_texts(&sources, &mut used);
    if is_text {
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
    let most = (docs as usize / DOCS_FOR_A_SET).clamp(FEW_SETS, MOST_SETS);
    // Each text here is in a document.
    let mut sets = Sets::new(most, texts.len() <= most);
    drop(texts);
    let count = values.len();
    let mut present = vec![0u8; (docs as usize).div_ceil(8)];
    // With one value at most, there is one for every document in the end.
    let fill_missing = !has_several && count < docs as usize;
    let mut one_each = Vec::with_capacity(if fill_missing { docs as usize } else { 0 });
    let (mut doc, mut start) = (0u32, 0);
    for ((source, _), &end) in places().zip(&ends) {
        let of_doc = &mut values[start..end as usize];
        if is_text {
            let new_places = &used[source];
            for at in &mut *of_doc {
                *at = f64::from(new_places.get(*at as u32));
            }
            of_doc.sort_unstable_by(f64::total_cmp);
        }
        for &value in &*of_doc {
            sets.add(value, doc);
        }
        if !of_doc.is_empty() {
            present[doc as usize / 8] |= 1 << (doc % 8);
        }
        if fill_missing {
            one_each.push(of_doc.first().copied().unwrap_or(f64::NAN));
        }
        start = end as usize;
        doc += 1;
    }
    if doc != docs {
        return Err(io::Error::other("own fields of other documents than those of the segment"));
    }
    if has_several {
        let ends: Vec<f64> = ends.into_iter().map(f64::from).collect();
        parts.push((Is::Ends, column::pack(&ends)?));
        parts.push((Is::Present, present));
    } else if count < docs as usize {
        // What is missing takes a value of its block, so that it needs no room there.
        for block in one_each.chunks_mut(BLOCK) {
            let known = block.iter().copied().find(|value| !value.is_nan()).unwrap_or(0.0);
            block.iter_mut().filter(|value| value.is_nan()).for_each(|value| *value = known);
        }
        parts.push((Is::Present, present));
    }
    parts.push((Is::Values, column::pack(if fill_missing { &one_each } else { &values })?));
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
    found: Option<Vec<(f64, Vec<u32>)>>,
    /// Where each value is in `found`, by its bits.
    places: KeyedMap<u64, usize>,
    /// The value before, as many documents have the same as the one before them.
    last: Option<(u64, usize)>,
}

impl Sets {
    fn new(most: usize, are_few: bool) -> Self {
        let found = are_few.then(Vec::new);
        Self { most, found, places: KeyedMap::default(), last: None }
    }

    fn add(&mut self, value: f64, doc: u32) {
        let Some(sets) = &mut self.found else { return };
        let bits = value.to_bits();
        let last = self.last.filter(|(last, _)| *last == bits);
        let (_, at) = last.unwrap_or_else(|| {
            let at = *self.places.entry(bits).or_insert_with(|| {
                sets.push((value, Vec::new()));
                sets.len() - 1
            });
            (bits, at)
        });
        self.last = Some((bits, at));
        sets[at].1.push(doc);
        if sets.len() > self.most {
            self.found = None;
        }
    }

    /// In the order of the values.
    fn finish(self) -> Option<Vec<(f64, Vec<u32>)>> {
        let mut sets = self.found?;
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
    #[cfg(not(target_family = "wasm"))]
    pub(crate) const fn file(&self) -> &Checked {
        &self.file
    }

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

    /// Whether it has the fields of these settings, and the same of them order the disk.
    pub(crate) fn fits(&self, schema: &IndexSchema) -> bool {
        let names = self.names.iter().map(String::as_str);
        let wanted = schema.fields.own.iter().map(|(name, kind)| (name, kind as u8));
        self.order == schema.fields.disk_places()
            && names.zip(self.kinds.iter().copied()).eq(wanted)
    }

    fn place_of(&self, (name, kind): (&str, FieldKind)) -> Option<usize> {
        let mut fields = self.names.iter().zip(&self.kinds);
        fields.position(|(own, of)| own == name && *of == kind as u8)
    }

    /// Whether own fields decide where a document goes among equal ones.
    pub(crate) fn is_ordered(&self) -> bool {
        self.order.iter().any(Option::is_some)
    }

    fn read_once(&self, at: usize) -> Option<&()> {
        let read = || {
            for part in self.parts[at].iter().flatten() {
                self.file.slice(part.start, part.len());
            }
            let column = |is: Is| {
                let range = self.parts[at][is as usize].clone()?;
                Some(Column::open_checked(&self.file.raw()[range]).unwrap_or_else(|| {
                    self.file.why("a field column has a count that does not fit its bytes").stop()
                }))
            };
            for is in [Is::TextEnds, Is::SetEnds, Is::SetValues, Is::Ranks] {
                let _ = column(is);
            }
            let values =
                column(Is::Values).unwrap_or_else(|| self.file.why("a field has no values").stop());
            // Room is made for the values between two ends.
            if let Some(ends) = column(Is::Ends) {
                let mut prev = 0.0f64;
                let max = values.len() as f64;
                let mut ok = ends.len() == self.docs as usize;
                for block in 0..ends.block_count() {
                    let (lo, hi) = ends.bounds(block);
                    if !lo.is_finite() || !hi.is_finite() || prev > lo || lo > hi || hi > max {
                        ok = false;
                        break;
                    }
                    prev = hi;
                }
                if !ok || prev < max {
                    self.file.why("it says that its documents have more values than it has").stop();
                }
            } else if values.len() != self.docs as usize {
                self.file.why("a field has a wrong number of values").stop();
            }
        };
        Some(self.is_right.get(at)?.get_or_init(read))
    }

    /// The key for the largest value of a document in a field of numbers or dates, without opening the rest of the
    /// field, which takes longer than this. `None` when there is no such field.
    pub(super) fn key_of_largest(&self, at: usize, doc: u32) -> Option<u64> {
        self.read_once(at)?;
        let part = |is: Is| self.parts[at][is as usize].clone().map(|at| &self.file.raw()[at]);
        let column = |is| part(is).and_then(Column::open);
        let (values, doc) = (column(Is::Values)?, doc as usize);
        if let Some(ends) = column(Is::Ends) {
            let of_doc = part_of(ends, doc);
            let end = of_doc.end.min(values.len());
            let start = of_doc.start.min(end);
            return Some(number_key((start < end).then(|| values.get(end - 1))));
        }
        let has_value = |bits: &[u8]| bits[doc / 8] >> (doc % 8) & 1 == 1;
        Some(number_key(part(Is::Present).is_none_or(has_value).then(|| values.get(doc))))
    }

    /// A field. The first call reads all of its bytes, and ends the request when they have changed.
    pub(crate) fn field(&self, at: usize) -> Option<OwnColumn<'_>> {
        self.read_once(at)?;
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
    pub(crate) fn column_of(&self, field: (&str, FieldKind)) -> Option<OwnColumn<'_>> {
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

    /// Whether every document has one value.
    pub(super) const fn has_one_each(&self) -> bool {
        self.ends.is_none() && self.present.is_none()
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
    pub(crate) fn text(&self, at: usize) -> &'a [u8] {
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

    /// A block-caching reader for the first (lowest) value of each document.
    pub(crate) fn first_reader(&self) -> FirstValueReader<'a> {
        FirstValueReader {
            column: *self,
            values: Reader::new(self.values),
            ends: self.ends.map(Reader::new),
        }
    }

    /// The first and the last value of a document, if it has one.
    pub(super) fn first_and_last(&self, doc: u32) -> Option<(f64, f64)> {
        let doc = doc as usize;
        if let Some(ends) = self.ends {
            let of_doc = part_of(ends, doc);
            let end = of_doc.end.min(self.values.len());
            let start = of_doc.start.min(end);
            return (start < end).then(|| (self.values.get(start), self.values.get(end - 1)));
        }
        self.has_value(doc).then(|| (self.values.get(doc), self.values.get(doc)))
    }
}

/// The bytes of the field were right, so these are the bytes that were written.
fn read_set(bytes: &[u8]) -> RoaringBitmap {
    RoaringBitmap::deserialize_from(bytes).unwrap_or_default()
}

/// Block-caching reader for the first (lowest) value of a document in an [`OwnColumn`].
pub(crate) struct FirstValueReader<'a> {
    column: OwnColumn<'a>,
    values: Reader<'a>,
    ends: Option<Reader<'a>>,
}

impl<'a> FirstValueReader<'a> {
    #[inline]
    pub(crate) fn first(&mut self, doc: u32) -> Option<f64> {
        let doc = doc as usize;
        if let Some(ends) = &mut self.ends {
            let start = doc.checked_sub(1).map_or(0.0, |before| ends.get(before)) as usize;
            let end = (ends.get(doc) as usize).min(self.column.values.len());
            if start >= end {
                return None;
            }
            let first = self.values.get(start);
            if end - start == 1 {
                return Some(first);
            }
            let Some(ranks) = self.column.ranks() else {
                return Some(first);
            };
            let mut best = first;
            let mut best_rank = ranks.get(first as usize);
            for at in start + 1..end {
                let v = self.values.get(at);
                let rank = ranks.get(v as usize);
                if rank.total_cmp(&best_rank).then_with(|| v.total_cmp(&best)).is_lt() {
                    best = v;
                    best_rank = rank;
                }
            }
            Some(best)
        } else {
            self.column.has_value(doc).then(|| self.values.get(doc))
        }
    }

    #[inline]
    pub(crate) fn text(&self, at: usize) -> &'a [u8] {
        self.column.text(at)
    }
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
            // An end that is wrong in a file without checksums must not reserve gigabytes.
            let end = end.min(self.column.values.len());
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
    use crate::own::Extras;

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
            tables[usize::from(doc > 170)].push(&schema, [""; 4], &Extras::read(&extra)).unwrap();
        }
        let sources = tables.each_ref().map(Source::Table);
        let places = || (0..300).map(|doc| if doc < 171 { (0, doc) } else { (1, doc - 171) });
        write(dir, &schema, 300, &sources, &|| Box::new(places())).unwrap();
        OwnFile::open(Checked::unchecked(&dir.join(FILE)).unwrap(), KINDS.len(), 300).unwrap()
    }

    #[test]
    fn a_part_keeps_only_the_texts_of_its_documents() {
        let dir = std::env::temp_dir().join(format!("talon_own_part_{}", std::process::id()));
        let part = dir.join("part");
        std::fs::create_dir_all(&part).unwrap();
        let schema =
            IndexSchema { fields: FieldList::new(KINDS).unwrap(), ..IndexSchema::default() };
        let file = written(&dir);
        let sources = [Source::Segment(&file), Source::Segment(&file)];
        let columns: Vec<_> = sources.iter().map(|&s| Values::of(s, 0)).collect();
        let mut used =
            [TextPlaces::new(columns[0].as_ref(), 1), TextPlaces::new(columns[1].as_ref(), 0)];
        let mut one = file.field(0).unwrap().reader();
        used[0].set(one.read(1)[0] as u32, 0);
        assert_eq!(sort_texts(&columns, &mut used), ["text 1"]);
        let sizes = used.map(|map| match map {
            TextPlaces::Whole(slots) => slots.len(),
            TextPlaces::Part(slots) => slots.len(),
        });
        assert_eq!(sizes, [1, 0]);
        let mut table = Table::default();
        table
            .push(
                &schema,
                [""; 4],
                &Extras::read(r#"{"one":"text 1","several":["a1","b"],"few":1,"many":0.125}"#),
            )
            .unwrap();
        write(&part, &schema, 1, &[Source::Table(&table)], &|| Box::new([(0, 0)].into_iter()))
            .unwrap();
        let expected = std::fs::read(part.join(FILE)).unwrap();
        write(&part, &schema, 1, &sources, &|| Box::new([(0, 1)].into_iter())).unwrap();
        assert_eq!(std::fs::read(part.join(FILE)).unwrap(), expected);
        std::fs::remove_dir_all(dir).unwrap();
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

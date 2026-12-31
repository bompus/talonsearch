//! Reads the text of a search into a tree.
//!
//! People type anything, so reading never fails: a sign that makes no sense is left out, and a note
//! says which one and why. `strict_syntax` refuses a text with a note.

use crate::analyzer::{
    as_typed, cjk_cluster_len, is_cjk, is_cjk_compound, is_cjk_start, lowercase,
    possessive_tail_len, typed_words, words_contiguous, words_grouped_cjk, words_with_cont,
};
use crate::combined::{combine, too_deep, Lists};
use crate::doc::{FieldMask, QueryKind, MAX_QUERY_BYTES, MAX_QUERY_WORDS};
use crate::fold::{in_word, is_mark, word_len, word_len_non_cjk};
use crate::keyed::KeyedSet;
use crate::mapping::closest;
use std::borrow::Cow;
use std::hash::Hash;

const OR_EXCLUDED: &str =
    "OR does not join an excluded word, which is left out of all results; put it at the end";
const NO_PARTNER: &str = "the parenthesis has no partner";
const NOTHING_INSIDE: &str = "there is nothing in the parentheses";
const FIELD_EXCLUDED: &str =
    "excluded parts are looked for in every field; `-(@title draft)` excludes in one";
/// Brackets inside each other, of which most do nothing when there are so many.
const MOST_BRACKETS: usize = 32;
/// Words and signs in a text. No search that makes sense has nearly as many signs around its words.
const MOST_PIECES: usize = 8 * MAX_QUERY_WORDS;

/// The fields that a name in a text stands for.
pub(crate) trait FieldNames {
    /// `None` when no text field has the name.
    fn find(&self, name: &str) -> Option<[bool; 4]>;
    /// The names of the text fields, the caller's own among them.
    fn all(&self) -> Vec<&str>;
    /// Whether the index has a `heading` field; without one, `@(title,code,body)` covers all fields.
    fn has_heading(&self) -> bool {
        true
    }
}

/// The names that an index has when nothing is mapped.
pub(crate) struct BuiltIn;

impl FieldNames for BuiltIn {
    fn find(&self, name: &str) -> Option<[bool; 4]> {
        let found = ["title", "code", "body", "heading"].map(|f| f.eq_ignore_ascii_case(name));
        found.contains(&true).then_some(found)
    }

    fn all(&self) -> Vec<&str> {
        vec!["code", "title", "heading", "body"]
    }
}

/// A sign that was left out, or that is easily misread.
pub(crate) struct Note<'q> {
    pub(crate) piece: &'q str,
    pub(crate) why: Cow<'static, str>,
}

pub(crate) struct Read<'q> {
    pub(crate) tree: QueryKind,
    /// Words that no result has in any field.
    pub(crate) exclude_terms: Vec<String>,
    /// The first sign that was left out.
    pub(crate) note: Option<Note<'q>>,
    /// The plain words that are searched for, as they stand in the text.
    pub(crate) words: Vec<&'q str>,
    /// The fields that a word at the end of the text is looked for in.
    pub(crate) last_fields: FieldMask,
    /// Why the text is too large to be a search.
    pub(crate) refused: Option<String>,
}

impl Read<'_> {
    /// A text that is not searched for.
    fn without(tree: QueryKind, refused: Option<String>) -> Self {
        let (exclude_terms, words, last_fields) = (Vec::new(), Vec::new(), FieldMask::All);
        Self { tree, exclude_terms, note: None, words, last_fields, refused }
    }

    fn refused(why: String) -> Self {
        let (terms, field_mask) = (Vec::new(), FieldMask::All);
        let nothing = QueryKind::Terms { terms, require_all: false, field_mask, highlight: false };
        Self::without(nothing, Some(why))
    }
}

impl Note<'_> {
    /// The error for the caller of a search with this `text`.
    pub(crate) fn error(&self, text: &str) -> String {
        let Self { piece, why } = self;
        let at = text[..piece.as_ptr().addr() - text.as_ptr().addr()].chars().count() + 1;
        let shown: String = piece.chars().take(40).collect();
        format!("invalid search: `{shown}` at character {at}: {why}")
    }
}

/// Keeps the note that stands first in the text.
fn keep<'q, W: Into<Cow<'static, str>>>(
    first: &mut Option<Note<'q>>,
    piece: &'q str,
    why: impl FnOnce() -> W,
) {
    if first.as_ref().is_none_or(|n| piece.as_ptr().addr() < n.piece.as_ptr().addr()) {
        *first = Some(Note { piece, why: why().into() });
    }
}

#[derive(Clone, Copy)]
enum Sign<'q> {
    Words(&'q str),
    Phrase {
        inner: &'q str,
        slop: u32,
        open: [bool; 2],
    },
    Prefix(&'q str),
    Part(&'q str),
    Typo {
        word: &'q str,
        max_dist: u8,
    },
    Star,
    And,
    Or,
    /// `-` right before what it excludes, or `NOT`.
    Not {
        dash: bool,
    },
    Open,
    Close,
    Fields(FieldMask),
}

struct Piece<'q> {
    sign: Sign<'q>,
    text: &'q str,
}

fn is_word(text: &str) -> bool {
    !text.is_empty() && word_len(text) == text.len() && words_contiguous(text).nth(1).is_none()
}

const fn mask_of([title, code, body, heading]: [bool; 4]) -> FieldMask {
    match (title, code, body, heading) {
        (true, false, false, false) => FieldMask::Title,
        (false, true, false, false) => FieldMask::Code,
        (false, false, true, false) => FieldMask::Body,
        (false, false, false, true) => FieldMask::Heading,
        (true, true, false, false) => FieldMask::TitleAndCode,
        _ => FieldMask::All,
    }
}

struct Lexer<'q, 'f> {
    text: &'q str,
    at: usize,
    names: &'f dyn FieldNames,
    /// `MOST_PIECES` at most.
    pieces: Vec<Piece<'q>>,
    has_more: bool,
    first_note: Option<Note<'q>>,
}

impl<'q> Lexer<'q, '_> {
    fn note(&mut self, piece: &'q str, why: &'static str) {
        keep(&mut self.first_note, piece, || why);
    }

    fn push(&mut self, sign: Sign<'q>, len: usize) {
        if self.pieces.len() == MOST_PIECES {
            self.has_more = true;
        } else {
            self.pieces.push(Piece { sign, text: &self.text[self.at..self.at + len] });
        }
        self.at += len;
    }

    /// Whether what comes next is excluded by a `-` right before it.
    fn after_dash(&self) -> bool {
        let last = self.pieces.last();
        last.is_some_and(|p| {
            matches!(p.sign, Sign::Not { dash: true })
                && p.text.as_ptr().addr() + 1 == self.text.as_ptr().addr() + self.at
        })
    }

    fn run(&mut self) {
        while let Some(c) = self.text[self.at..].chars().next().filter(|_| !self.has_more) {
            let rest = &self.text[self.at..];
            let next = rest[c.len_utf8()..].chars().next();
            match c {
                _ if c.is_whitespace() => self.at += c.len_utf8(),
                '|' => self.push(Sign::Or, 1),
                '(' => self.push(Sign::Open, 1),
                '-' if next.is_none_or(|n| n.is_whitespace() || n == '|') => {
                    let why = "to exclude a word, write `-` right before it, as in `-blue`";
                    self.note(&rest[..1], why);
                    self.push(Sign::Words(&rest[..1]), 1);
                }
                '-' => self.push(Sign::Not { dash: true }, 1),
                '"' if self.phrase(rest) => {}
                '@' if !self.after_dash() && self.fields(rest) => {}
                _ => self.token(rest),
            }
        }
    }

    /// Takes a phrase, if the quote has a partner.
    fn phrase(&mut self, rest: &'q str) -> bool {
        let Some(inner) = rest[1..].find('"').map(|end| &rest[1..=end]) else {
            return false;
        };
        let mut len = inner.len() + 2;
        // `"*foo bar*"`: the first word can be cut at its start, the last at its end.
        let words = inner.trim();
        let from_star = words.strip_prefix('*').filter(|w| w.starts_with(in_word));
        let words = from_star.unwrap_or(words);
        let to_star = words.strip_suffix('*').filter(|w| w.ends_with(in_word));
        let words = to_star.unwrap_or(words);
        let mut open = [from_star.is_some(), to_star.is_some()];
        if words.contains('*') {
            let why = "in quotes, `*` works at the start of the first word and at the end of the last, as in `\"*foo bar*\"`";
            self.note(&rest[..len], why);
        }
        // `word~1`, `word~` and `~word` look for typos outside of quotes. `10~20` is a range.
        let is_typo = |w: &&str| {
            let is_number = |n: &str| n.bytes().all(|b| b.is_ascii_digit());
            w.split_once('~').is_some_and(|(word, n)| {
                (word.is_empty() && is_word(n) && !is_number(n))
                    || (is_word(word) && !is_number(word) && is_number(n))
            })
        };
        let bare = |w: &'q str| w.trim_matches(|c: char| c != '~' && !in_word(c));
        if let Some(word) = words.split_whitespace().map(bare).find(is_typo) {
            let why = "in quotes, `~` looks for no typos; `\"foo bar\"~3` allows up to 3 words in between";
            let at = rest.find(word).unwrap_or(0);
            self.note(&rest[at..at + word.len()], why);
        }
        if open == [true, true] && is_word(words) && lowercase(words).len() == 1 {
            self.note(&rest[..len], "a part of a word needs two letters or more");
            open = [false, false];
        }
        let mut slop = 0;
        let tail = rest[len..].trim_start();
        if let Some(digits) = tail.strip_prefix('~') {
            let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
            if end > 0 {
                let asked = digits[..end].parse().unwrap_or(u32::MAX);
                slop = asked.min(32);
                len = rest.len() - tail.len() + 1 + end;
                if asked > 32 {
                    self.note(tail, "a phrase can have up to 32 words between its own");
                }
            }
        }
        let behind = &rest[len..];
        if behind.starts_with(|c| in_word(c) || "\"*~@(-".contains(c)) {
            self.note(behind, "put a space behind the phrase");
        }
        self.push(Sign::Phrase { inner, slop, open }, len);
        true
    }

    /// Takes `@title` or `@(title,code)`, if there are such fields.
    fn fields(&mut self, rest: &'q str) -> bool {
        let grouped = rest.starts_with("@(");
        let (names, len) = if grouped {
            // No list goes on past the next `(`. So nothing is read twice when many are wrong.
            let end = rest[2..].find(['(', ')']).map(|end| end + 2);
            let close = end.filter(|&end| rest[end..].starts_with(')'));
            let Some(close) = close else {
                self.note(rest, "the list of fields has no `)`");
                return false;
            };
            (&rest[2..close], close + 1)
        } else {
            // Where a word ends as well, or `@a|@b` is read again from each `@`.
            let end = rest.find(|c: char| c.is_whitespace() || c == '|').unwrap_or(rest.len());
            let end = rest[..end].trim_end_matches(')').len();
            (&rest[1..end], end)
        };
        if !grouped && names.contains(',') {
            let why = "several fields are written in parentheses, as in `@(title,code)`";
            self.note(names, why);
            return false;
        }
        let mut found = [false; 4];
        let mut known = false;
        for name in names.split([',', ' ']).filter(|n| !n.is_empty()) {
            let one = if !grouped && name.eq_ignore_ascii_case("title_and_code") {
                Some([true, true, false, false])
            } else {
                self.names.find(name)
            };
            if let Some(one) = one {
                known = true;
                found.iter_mut().zip(one).for_each(|(f, o)| *f |= o);
            } else {
                keep(&mut self.first_note, name, || {
                    let all = self.names.all();
                    let hint = closest(name, all.iter().copied()).map_or_else(
                        || format!("the fields to search in are {}", all.join(", ")),
                        |near| format!("did you mean `@{near}`?"),
                    );
                    format!("no field to search in has this name; {hint}")
                });
            }
        }
        if !known {
            if names.trim_matches([',', ' ']).is_empty() {
                self.note(rest, "`@` needs the name of a field, as in `@title mug`");
            }
            return false;
        }
        if grouped && names.split(',').any(|name| name.trim().is_empty()) {
            self.note(names, "the name of a field is missing beside a comma");
        }
        let is_valid = matches!(
            found,
            [true, false | true, false, false]
                | [false, true, false, false]
                | [false, false, true, false]
                | [false, false, false, true]
                | [true, true, true, true]
        ) || (found == [true, true, true, false] && !self.names.has_heading());
        if !is_valid {
            let why = "a search is in one field, in title and code together, or in all";
            self.note(names, why);
        }
        self.push(Sign::Fields(mask_of(found)), len);
        true
    }

    /// Takes everything up to a space or `|`, without the brackets that close a group.
    fn token(&mut self, rest: &'q str) {
        let end = rest.find(|c: char| c.is_whitespace() || c == '|').unwrap_or(rest.len());
        let token = &rest[..end];
        let tail = token.trim_end_matches(|c: char| !c.is_alphanumeric()).len();
        // Brackets inside a word are part of it, as in `f(x)`.
        let (mut own, mut body, mut closing) = (0, token, 0);
        for (i, c) in token.char_indices() {
            match c {
                '(' => own += 1,
                ')' if own > 0 => own -= 1,
                ')' if i < tail => self.note(&token[i..], "put a space behind the parenthesis"),
                ')' => {
                    if closing == 0 {
                        body = &token[..i];
                    }
                    closing += 1;
                }
                _ => {}
            }
        }
        if own > 0 {
            self.note(token, NO_PARTNER);
        }
        // `-AND` excludes the word.
        let is_sign = !self.after_dash();
        let sign = match body {
            "AND" if is_sign => Sign::And,
            "OR" if is_sign => Sign::Or,
            "NOT" if is_sign => Sign::Not { dash: false },
            _ => self.word(body),
        };
        if !body.is_empty() {
            self.push(sign, body.len());
        }
        let after = self.at + token.len() - body.len();
        let behind = &token[body.len()..];
        if let Some(at) = behind.find(['"', '*', '~', '@', '(', '-']).filter(|_| closing > 0) {
            self.note(
                &behind[at..],
                "right behind a parenthesis a sign has no effect; put a space before it",
            );
        }
        for _ in 0..closing {
            let bracket = self.text[self.at..].find(')').unwrap_or(0);
            self.at += bracket;
            self.push(Sign::Close, 1);
        }
        self.at = after;
    }

    /// What a word with its signs means.
    fn word(&mut self, token: &'q str) -> Sign<'q> {
        let words = Sign::Words(token);
        let bare = token.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '@');
        if bare.starts_with('@') {
            let start = bare.len() == token.len() && !self.after_dash();
            // A name that is no field has its own note.
            if !start {
                let why = "a field is named at the start of a word; `-(@title draft)` excludes in one field";
                self.note(token, why);
            }
            return words;
        }
        if let Some((name, _)) = bare.split_once(':') {
            let all = self.names.all();
            if let Some(f) = all.iter().find(|f| f.eq_ignore_ascii_case(name)) {
                keep(&mut self.first_note, token, || {
                    format!("to search in one field, start with `@{f}`")
                });
            }
        }
        if token.contains('"') {
            let quote = &token[token.find('"').unwrap_or(0)..];
            self.note(quote, "the quote has no partner; a phrase is `\"red mug\"`");
        }
        if token == "*" {
            return Sign::Star;
        }
        if token.contains('~') {
            let read = token.strip_prefix('~').map_or_else(
                || token.split_once('~'),
                |word| (!word.contains('~')).then_some((word, "1")),
            );
            let is_number = |n: &str| n.bytes().all(|b| b.is_ascii_digit());
            let Some((word, n)) = read.filter(|(w, n)| is_word(w) && is_number(n)) else {
                self.note(token, "with `*` or `~`, a word has letters and digits only");
                return words;
            };
            if !matches!(n, "1" | "2") {
                self.note(token, "write `word~1` or `word~2`, for one or two typos");
            }
            let max_dist = if n.is_empty() || n == "0" || n == "1" { 1 } else { 2 };
            return Sign::Typo { word, max_dist };
        }
        if token.contains('*') {
            let start = token.strip_suffix('*');
            let part = start.and_then(|t| t.strip_prefix('*'));
            if let Some(part) = part.filter(|p| is_word(p) && lowercase(p).len() >= 2) {
                return Sign::Part(part);
            }
            if let Some(start) = start.filter(|p| is_word(p)) {
                return Sign::Prefix(start);
            }
            let why = match part {
                Some(p) if lowercase(p).len() == 1 => "a part of a word needs two letters or more",
                Some(_) => "with `*` or `~`, a word has letters and digits only",
                None => "write `mug*` for the start of a word, and `*mug*` for any part of it",
            };
            self.note(token, why);
        }
        words
    }
}

/// One thing to look for in a list.
enum Item {
    /// Words with nothing but space or punctuation between them. In a `group` of their own one is
    /// enough, also where the words around it are all required.
    Words {
        fields: FieldMask,
        words: Vec<String>,
        group: bool,
    },
    Part {
        fields: FieldMask,
        needle: String,
    },
    /// `required` when a phrase or a part of a word is in it.
    Other {
        tree: QueryKind,
        required: bool,
    },
}

impl Item {
    const fn is_required(&self) -> bool {
        match self {
            Self::Words { .. } => false,
            Self::Part { .. } => true,
            Self::Other { required, .. } => *required,
        }
    }
}

/// What stands between two `OR`.
#[derive(Default)]
struct Run {
    and: bool,
    explicit_and: bool,
    items: Vec<Item>,
}

impl Run {
    const fn new(default_and: bool) -> Self {
        Self { and: default_and, explicit_and: false, items: Vec::new() }
    }
}

/// What stands last in a list.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Last {
    Nothing,
    Item,
    Excluded,
}

/// What stands in a pair of brackets, or the whole text.
struct List<'q> {
    fields: FieldMask,
    /// The place in `Reader::fields` of the field that holds here.
    field: Option<usize>,
    /// The bracket that opens it.
    open: &'q str,
    runs: Vec<Run>,
    none: Vec<Item>,
    star: Option<&'q str>,
    /// The sign that waits for a word.
    waiting: Option<(Sign<'q>, &'q str)>,
    last: Last,
    /// The sign of the first exclusion.
    not: Option<&'q str>,
    /// The first group that has only exclusions.
    only_not: Option<&'q str>,
}

impl<'q> List<'q> {
    fn new(fields: FieldMask, field: Option<usize>, open: &'q str, default_and: bool) -> Self {
        Self {
            fields,
            field,
            open,
            runs: vec![Run::new(default_and)],
            none: Vec::new(),
            star: None,
            waiting: None,
            last: Last::Nothing,
            not: None,
            only_not: None,
        }
    }
}

/// Excluded brackets: a plain list, of which each is left out.
struct Excluded<'q> {
    open: &'q str,
    fields: FieldMask,
    /// How many brackets are open in it, itself among them.
    depth: usize,
    /// Whether anything stands in it before.
    begun: bool,
    /// Whether it leaves out anything.
    any: bool,
}

/// Leaves out what is there a second time.
fn different<T: Clone + Eq + Hash>(list: &mut Vec<T>) {
    let mut seen = KeyedSet::default();
    list.retain(|x| seen.insert(x.clone()));
}

/// The parts that a list has for `items`. Words of the same fields are one part.
fn parts_of(items: Vec<Item>, all: bool) -> Vec<QueryKind> {
    let terms = |fields, words, require_all| QueryKind::Terms {
        terms: words,
        require_all,
        field_mask: fields,
        highlight: false,
    };
    // Parts of words alone are a search of their own kind.
    let first =
        items.first().map(|i| if let Item::Part { fields, .. } = i { Some(*fields) } else { None });
    if let Some(Some(field_mask)) = first {
        if items.iter().all(|i| matches!(i, Item::Part { fields, .. } if *fields == field_mask)) {
            let needle = |i| if let Item::Part { needle, .. } = i { Some(needle) } else { None };
            let mut needles: Vec<String> = items.into_iter().filter_map(needle).collect();
            different(&mut needles);
            return vec![if needles.len() == 1 {
                QueryKind::Infix { needle: needles.remove(0), field_mask, highlight: false }
            } else {
                QueryKind::InfixTerms { needles, require_all: all, field_mask, highlight: false }
            }];
        }
    }
    let mut out: Vec<QueryKind> = Vec::new();
    let mut seen = KeyedSet::default();
    let mut words_at: Vec<(FieldMask, usize)> = Vec::new();
    for item in items {
        let kind = match item {
            Item::Words { fields, words, group }
                if !(all
                    && group
                    && (words.len() > 1 || words.iter().any(|w| is_cjk_compound(w)))) =>
            {
                if let Some(&(_, at)) = words_at.iter().find(|(f, _)| *f == fields) {
                    if let QueryKind::Terms { terms, .. } = &mut out[at] {
                        terms.extend(words);
                    }
                    continue;
                }
                words_at.push((fields, out.len()));
                out.push(terms(fields, words, all));
                continue;
            }
            Item::Words { fields, words, .. } => terms(fields, words, false),
            Item::Part { fields, needle } => {
                QueryKind::Infix { needle, field_mask: fields, highlight: false }
            }
            Item::Other { tree, .. } => tree,
        };
        if seen.insert(kind.clone()) {
            out.push(kind);
        }
    }
    out
}

struct Reader<'q> {
    lists: Vec<List<'q>>,
    excluded: Option<Excluded<'q>>,
    /// Each field that was typed, and whether anything was looked for in it.
    fields: Vec<(&'q str, bool)>,
    first_note: Option<Note<'q>>,
    words: Vec<&'q str>,
    default_and: bool,
}

impl<'q> Reader<'q> {
    fn note(&mut self, piece: &'q str, why: &'static str) {
        keep(&mut self.first_note, piece, || why);
    }

    fn list(&mut self) -> &mut List<'q> {
        // The list of the whole text is never closed.
        self.lists.last_mut().expect("a list is open")
    }

    /// `AND` or `OR`.
    fn join(&mut self, sign: Sign<'q>, text: &'q str) {
        let or = matches!(sign, Sign::Or);
        let default_and = self.default_and;
        let list = self.list();
        let why = match list.last {
            Last::Nothing => Some("it needs a word on both sides; in lower case it is a word"),
            Last::Excluded if or => Some(OR_EXCLUDED),
            _ => None,
        };
        if or {
            list.runs.push(Run::new(default_and));
        } else if let Some(run) = list.runs.last_mut() {
            run.and = true;
            run.explicit_and = true;
        }
        (list.waiting, list.last) = (Some((sign, text)), Last::Nothing);
        if let Some(why) = why {
            self.note(text, why);
        }
    }

    fn not(&mut self, sign: Sign<'q>, text: &'q str) {
        let list = self.list();
        let why = match list.waiting.replace((sign, text)) {
            Some((Sign::Not { .. }, _)) => Some("there are two in a row"),
            Some((Sign::Or, _)) => Some(OR_EXCLUDED),
            _ => None,
        };
        list.last = Last::Nothing;
        list.not.get_or_insert(text);
        let field = list.field;
        if let Some(why) = why {
            self.note(text, why);
        }
        if let Some(&(field, false)) = field.and_then(|at| self.fields.get(at)) {
            self.note(field, FIELD_EXCLUDED);
        }
    }

    /// Adds what a sign or a group stands for, to be left out if a `-` or `NOT` waits for it.
    fn put(&mut self, item: Item) {
        let list = self.list();
        if matches!(list.waiting.take(), Some((Sign::Not { .. }, _))) {
            list.last = Last::Excluded;
            return list.none.push(item);
        }
        list.last = Last::Item;
        if let Some(run) = list.runs.last_mut() {
            run.items.push(item);
        }
    }

    /// `*`, or a group that finds everything.
    fn star(&mut self, text: &'q str) {
        if self.list().star.is_some() {
            return self.note(text, "one `*` finds everything already");
        }
        self.list().star = Some(text);
    }

    /// Something is looked for in the field that holds here.
    fn use_field(&mut self) {
        if let Some(at) = self.list().field {
            self.fields[at].1 = true;
        }
    }

    fn take(&mut self, piece: &Piece<'q>, prefix_end: Option<usize>) {
        let Piece { sign, text } = *piece;
        if self.excluded.is_some() {
            return self.leave_out(sign, text);
        }
        let excluded = matches!(self.list().waiting, Some((Sign::Not { .. }, _)));
        let fields = if excluded { FieldMask::All } else { self.list().fields };
        if let (Sign::Words(token), false, Some(end)) = (sign, excluded, prefix_end) {
            let mut found: Vec<&'q str> = typed_words(token).collect();
            if let Some(last) = found.pop() {
                if let Some((head, tail)) = split_trailing_prefix(last, end) {
                    self.use_field();
                    if head.is_empty() {
                        if !found.is_empty() {
                            self.words.extend(found.iter().copied());
                            let words = found.into_iter().map(as_typed).collect();
                            self.put(Item::Words { fields, words, group: false });
                        }
                        let tree = QueryKind::Prefix {
                            prefix: as_typed(tail),
                            field_mask: fields,
                            highlight: false,
                            prefer_exact: true,
                        };
                        self.put(Item::Other { tree, required: false });
                        return;
                    }
                    // Mixed-script trailing compound (e.g. `東京tower` / `東京tow`): preserve the
                    // contiguous spelling in a `Prefix { prefer_exact: true }` node so exact
                    // compound synonyms resolve alongside the split trailing-prefix match while
                    // staying distinguishable from spaced `東京 tower`.
                    let default_and = self.list().runs.last().is_some_and(|r| r.and);
                    self.words.extend(found.iter().copied());
                    self.words.push(last);
                    let contiguous = QueryKind::Prefix {
                        prefix: as_typed(last),
                        field_mask: fields,
                        highlight: false,
                        prefer_exact: true,
                    };
                    if default_and {
                        if !found.is_empty() {
                            let words = found.into_iter().map(as_typed).collect();
                            self.put(Item::Words { fields, words, group: false });
                        }
                        self.put(Item::Other { tree: contiguous, required: false });
                    } else {
                        found.push(head);
                        let words = found.into_iter().map(as_typed).collect();
                        self.put(Item::Words { fields, words, group: false });
                        let tail_prefix = QueryKind::Prefix {
                            prefix: as_typed(tail),
                            field_mask: fields,
                            highlight: false,
                            prefer_exact: true,
                        };
                        self.put(Item::Other { tree: tail_prefix, required: false });
                        self.put(Item::Other { tree: contiguous, required: false });
                    }
                    return;
                }
            }
        }
        match sign {
            Sign::And | Sign::Or => self.join(sign, text),
            Sign::Not { .. } => self.not(sign, text),
            Sign::Fields(_) if excluded => self.note(text, FIELD_EXCLUDED),
            Sign::Fields(fields) => {
                self.fields.push((text, false));
                let field = Some(self.fields.len() - 1);
                let list = self.list();
                (list.fields, list.field) = (fields, field);
            }
            Sign::Open if excluded => {
                let (begun, any) = (false, false);
                self.excluded = Some(Excluded { open: text, fields, depth: 1, begun, any });
            }
            Sign::Open => {
                let field = self.list().field;
                self.lists.push(List::new(fields, field, text, self.default_and));
            }
            Sign::Close => self.close(),
            Sign::Star if !excluded => self.star(text),
            _ => {
                if let Some(item) = self.item(sign, text, fields, excluded) {
                    if !excluded {
                        self.use_field();
                    }
                    self.put(item);
                } else if excluded {
                    self.list().waiting = None;
                    self.note(text, "it has no word to exclude");
                }
            }
        }
    }

    /// Takes a sign in excluded brackets. Every word there is left out, whatever stands around it.
    fn leave_out(&mut self, sign: Sign<'q>, text: &'q str) {
        let Some(out) = &mut self.excluded else { return };
        let begun = std::mem::replace(&mut out.begun, true);
        let fields = out.fields;
        match sign {
            Sign::Close if out.depth == 1 => {
                let (open, any) = (out.open, out.any);
                self.excluded = None;
                let list = self.list();
                (list.waiting, list.last) = (None, Last::Excluded);
                if !any {
                    self.note(open, NOTHING_INSIDE);
                }
                return;
            }
            Sign::Close => out.depth -= 1,
            Sign::Open => out.depth += 1,
            Sign::Fields(fields) if !begun => {
                out.fields = fields;
                return;
            }
            Sign::Fields(_) | Sign::And | Sign::Or | Sign::Not { .. } | Sign::Star => {}
            _ => {
                if let Some(item) = self.item(sign, text, fields, true) {
                    self.list().none.push(item);
                    if let Some(out) = &mut self.excluded {
                        out.any = true;
                    }
                }
                return;
            }
        }
        let why = "excluded parentheses have only words, phrases and patterns, of which each is left out, and one field at their start";
        self.note(text, why);
    }

    /// What a word, a phrase or a pattern stands for, if it has a word.
    fn item(
        &mut self,
        sign: Sign<'q>,
        text: &'q str,
        fields: FieldMask,
        excluded: bool,
    ) -> Option<Item> {
        let highlight = false;
        Some(match sign {
            Sign::Words(token) => {
                if !excluded {
                    self.words.extend(typed_words(token));
                }
                let words: Vec<String> = typed_words(token).map(as_typed).collect();
                Item::Words { fields, words: Some(words).filter(|w| !w.is_empty())?, group: false }
            }
            Sign::Phrase { inner, slop, open: [mut open_start, mut open_end] } => {
                // No word starts with a mark, but what is left of one after a cut can.
                let mut terms: Vec<String> = Vec::new();
                let mut conts: Vec<bool> = Vec::new();
                let is_cut_mark = |c: char| is_mark(c) || matches!(c, '\u{FF9E}' | '\u{FF9F}');
                let (rest, first_continues_cjk) = if open_start {
                    let cut = &inner.trim_start()[1..];
                    if cut.starts_with(char::is_alphanumeric) && !cut.starts_with(is_cut_mark) {
                        (cut, false)
                    } else {
                        let marks_len = cut
                            .char_indices()
                            .find_map(|(i, c)| (!is_cut_mark(c)).then_some(i))
                            .unwrap_or(cut.len());
                        let after_marks = &cut[marks_len..];
                        if after_marks.chars().next().is_some_and(is_cjk_start) {
                            let c1 = cjk_cluster_len(after_marks);
                            let first_end = marks_len + c1;
                            if first_end > 0 {
                                terms.push(as_typed(&cut[..first_end]));
                                conts.push(false);
                            }
                            if after_marks[c1..].chars().next().is_some_and(is_cjk_start) {
                                // The CJK run continues past the cut fragment (e.g. `*\u{309a}くせい`):
                                // the next bigram starts at the CJK base inside `first` and overlaps it.
                                (after_marks, true)
                            } else {
                                let tail = possessive_tail_len(&cut[first_end..]);
                                (&cut[first_end + tail..], false)
                            }
                        } else {
                            let len = marks_len + word_len_non_cjk(after_marks);
                            let tail = if len > 0 { possessive_tail_len(&cut[len..]) } else { 0 };
                            if len > 0 {
                                terms.push(as_typed(&cut[..len]));
                                conts.push(false);
                            }
                            (&cut[len + tail..], false)
                        }
                    }
                } else {
                    (inner, false)
                };
                for (i, (w, cont)) in words_with_cont(rest).enumerate() {
                    terms.push(as_typed(w));
                    conts.push(cont || (first_continues_cjk && i == 0));
                }
                let cjk_cont = if conts.iter().any(|&c| c) { conts } else { Vec::new() };
                if terms.len() == 1 && open_start && open_end && lowercase(&terms[0]).len() < 2 {
                    self.note(text, "a part of a word needs two letters or more");
                    (open_start, open_end) = (false, false);
                }
                if terms.len() == 1 && slop > 0 {
                    self.note(text, "a phrase of one word has no words in between");
                }
                let tree = match (terms.len(), open_start, open_end) {
                    (0, ..) => {
                        self.note(text, "it has no word to search for");
                        return None;
                    }
                    // A phrase of one word finds what the word finds, and is left out as one.
                    (1, false, false) if excluded => {
                        return Some(Item::Words { fields, words: terms, group: false });
                    }
                    (1, true, true) => {
                        return Some(Item::Part { fields, needle: terms.remove(0) });
                    }
                    (1, false, true) => QueryKind::Prefix {
                        prefix: terms.remove(0),
                        field_mask: fields,
                        highlight,
                        prefer_exact: false,
                    },
                    _ => QueryKind::Phrase {
                        terms,
                        slop,
                        cjk_cont,
                        open_start,
                        open_end,
                        field_mask: fields,
                        highlight,
                    },
                };
                Item::Other { tree, required: true }
            }
            Sign::Part(needle) => Item::Part { fields, needle: lowercase(needle) },
            Sign::Prefix(start) => {
                let prefix = as_typed(start);
                let tree = QueryKind::Prefix {
                    prefix,
                    field_mask: fields,
                    highlight,
                    prefer_exact: false,
                };
                Item::Other { tree, required: false }
            }
            Sign::Typo { word, max_dist } => {
                let term = as_typed(word);
                let tree = QueryKind::Fuzzy { term, max_dist, field_mask: fields, highlight };
                Item::Other { tree, required: false }
            }
            _ => return None,
        })
    }

    /// The search for one phrase, pattern or word alone, as the lists would have it.
    fn single(&mut self, piece: &Piece<'q>) -> Option<QueryKind> {
        let highlight = false;
        let require_all = self.default_and;
        Some(match self.item(piece.sign, piece.text, FieldMask::All, false)? {
            Item::Words { fields: field_mask, words: terms, .. } => {
                QueryKind::Terms { terms, require_all, field_mask, highlight }
            }
            Item::Part { fields: field_mask, needle } => {
                QueryKind::Infix { needle, field_mask, highlight }
            }
            Item::Other { tree, .. } => tree,
        })
    }

    /// Notes what has had no effect at the end of a list.
    fn end(&mut self) {
        let list = self.list();
        let has_and = list.runs.iter().any(|run| run.and);
        let has_explicit_and = list.runs.iter().any(|run| run.explicit_and);
        let not = list.not.filter(|_| has_explicit_and && list.runs.len() > 1);
        let has_items = list.runs.iter().any(|run| !run.items.is_empty());
        let star = list.star.filter(|_| has_items);
        let is_required = list.runs.iter().flat_map(|run| &run.items).any(Item::is_required);
        let only_not = list.only_not.filter(|_| is_required && !has_and && list.runs.len() == 1);
        if let Some((_, text)) = list.waiting.take() {
            self.note(text, "it needs a word after it; in lower case it is a word");
        }
        if let Some(star) = star {
            self.note(star, "`*` finds everything only alone or before excluded words");
        }
        if let Some(group) = only_not {
            let why = "beside a phrase or a part of a word this group does nothing; exclude without parentheses, or put AND before it";
            self.note(group, why);
        }
        if let Some(text) = not {
            let why = "beside AND and OR it is not clear what this is left out of, which is all results; put what it belongs to in parentheses";
            self.note(text, why);
        }
    }

    fn close(&mut self) {
        self.end();
        let Some(list) = self.lists.pop() else { return };
        let open = list.open;
        let required = list.runs.iter().flat_map(|r| &r.items).any(Item::is_required);
        let found = finish(list);
        if found.as_ref().is_some_and(only_excludes) {
            self.list().only_not.get_or_insert(open);
        }
        self.put(match found {
            None => return self.note(open, NOTHING_INSIDE),
            Some(QueryKind::MatchAll) => return self.star(open),
            Some(QueryKind::Terms { terms, require_all, field_mask, .. })
                if !require_all || (terms.len() == 1 && !is_cjk_compound(&terms[0])) =>
            {
                Item::Words { fields: field_mask, words: terms, group: true }
            }
            Some(QueryKind::Infix { needle, field_mask, .. }) => {
                Item::Part { fields: field_mask, needle }
            }
            Some(tree) => Item::Other { tree, required },
        });
    }
}

/// Whether a group only leaves out documents, and so adds nothing to any score.
fn only_excludes(group: &QueryKind) -> bool {
    matches!(group, QueryKind::Combined { all, any, .. } if all.iter().chain(any).all(only_excludes))
}

/// What a list means, `None` when it has nothing to look for.
fn finish(mut list: List<'_>) -> Option<QueryKind> {
    let none = parts_of(list.none, false);
    let mut parts = Lists { none, ..Lists::default() };
    if list.runs.len() > 1 {
        let mut items = Vec::new();
        for run in list.runs {
            let splits = |item: &Item| {
                matches!(item, Item::Words { words, group: false, .. }
                    if words.len() > 1 || words.iter().any(|w| is_cjk_compound(w)))
            };
            if run.and && (run.items.len() > 1 || run.items.iter().any(splits)) {
                let required = run.items.iter().any(Item::is_required);
                let all = parts_of(run.items, true);
                let tree = combine(Lists { all, ..Lists::default() });
                items.push(Item::Other { tree, required });
            } else {
                items.extend(run.items);
            }
        }
        parts.any = parts_of(items, false);
    } else {
        let run = list.runs.pop().unwrap_or_default();
        if run.and {
            parts.all = parts_of(run.items, true);
        } else {
            let (required, others): (Vec<_>, Vec<_>) =
                run.items.into_iter().partition(Item::is_required);
            if required.is_empty() {
                parts.any = parts_of(others, false);
            } else {
                parts.all = parts_of(required, true);
                parts.prefer = parts_of(others, false);
            }
        }
    }
    if parts.all.is_empty() && parts.any.is_empty() && parts.none.is_empty() {
        return list.star.map(|_| QueryKind::MatchAll);
    }
    Some(combine(parts))
}

/// The words of a text that has no signs.
fn plain_words(text: &str) -> Option<Vec<&str>> {
    if text.len() > MOST_PIECES {
        return None;
    }
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return (!matches!(text, "AND" | "OR" | "NOT")).then(|| vec![text]);
    }
    let is_sign = |b: u8| matches!(b, b'|' | b'(' | b')' | b'-' | b'"' | b'@' | b'*' | b'~' | b':');
    if text.bytes().any(is_sign) {
        return None;
    }
    let found: Vec<&str> = typed_words(text).collect();
    let is_plain = !found.is_empty() && !found.iter().any(|w| matches!(*w, "AND" | "OR" | "NOT"));
    is_plain.then_some(found)
}

/// Splits a trailing word touching `text_end` into `(head, prefix_tail)` when eligible for
/// `prefix_last_term`. Plain non-CJK words of at least 2 folded characters return `("", word)`.
/// Mixed-script compounds ending in a non-CJK tail of at least 2 folded characters (such as
/// `東京tow`) return `("東京", "tow")`, while pure multi-bigram CJK compounds return `None`
/// because overlapping bigrams already match longer CJK runs.
fn split_trailing_prefix(word: &str, text_end: usize) -> Option<(&str, &str)> {
    if word.as_ptr().addr() + word.len() != text_end {
        return None;
    }
    if !is_cjk_compound(word) {
        return lowercase(word).chars().nth(1).is_some().then_some(("", word));
    }
    let tail = words_grouped_cjk(word).last()?;
    if tail.as_ptr().addr() + tail.len() != text_end {
        return None;
    }
    if tail.chars().next().is_some_and(is_cjk) {
        return None;
    }
    lowercase(tail).chars().nth(1).is_some().then(|| (&word[..word.len() - tail.len()], tail))
}

pub(crate) fn read<'q>(text: &'q str, names: &dyn FieldNames) -> Read<'q> {
    read_by(text, names, true, false, false)
}

pub(crate) fn read_with<'q>(
    text: &'q str,
    names: &dyn FieldNames,
    default_and: bool,
    prefix_last_term: bool,
) -> Read<'q> {
    read_by(text, names, true, default_and, prefix_last_term)
}

/// `read`, which goes the long way with every text unless it can be `direct`. Both ways read the same.
fn read_by<'q>(
    text: &'q str,
    names: &dyn FieldNames,
    direct: bool,
    default_and: bool,
    prefix_last_term: bool,
) -> Read<'q> {
    if text.len() > MAX_QUERY_BYTES {
        return Read::refused(format!(
            "invalid search: its text has {} bytes; the most is {MAX_QUERY_BYTES}",
            text.len()
        ));
    }
    let text_end = text.as_ptr().addr() + text.len();
    // Most texts are words alone or one pattern, and the lists would take longer than a small search.
    if let Some(mut words) = direct.then(|| plain_words(text)).flatten() {
        if prefix_last_term {
            if let Some((head, tail)) =
                words.last().copied().and_then(|w| split_trailing_prefix(w, text_end))
            {
                let last = words.pop().unwrap();
                if head.is_empty() {
                    let prefix = QueryKind::Prefix {
                        prefix: as_typed(tail),
                        field_mask: FieldMask::All,
                        highlight: false,
                        prefer_exact: true,
                    };
                    let tree = if words.is_empty() {
                        prefix
                    } else {
                        let terms = words.iter().map(|w| as_typed(w)).collect();
                        let before = QueryKind::Terms {
                            terms,
                            require_all: default_and,
                            field_mask: FieldMask::All,
                            highlight: false,
                        };
                        if default_and {
                            combine(Lists { all: vec![before, prefix], ..Lists::default() })
                        } else {
                            combine(Lists { any: vec![before, prefix], ..Lists::default() })
                        }
                    };
                    return Read { words, ..Read::without(tree, None) };
                }
                let contiguous = QueryKind::Prefix {
                    prefix: as_typed(last),
                    field_mask: FieldMask::All,
                    highlight: false,
                    prefer_exact: true,
                };
                let tree = if default_and {
                    if words.is_empty() {
                        contiguous
                    } else {
                        let terms = words.iter().map(|w| as_typed(w)).collect();
                        let before = QueryKind::Terms {
                            terms,
                            require_all: true,
                            field_mask: FieldMask::All,
                            highlight: false,
                        };
                        combine(Lists { all: vec![before, contiguous], ..Lists::default() })
                    }
                } else {
                    let mut terms: Vec<String> = words.iter().map(|w| as_typed(w)).collect();
                    terms.push(as_typed(head));
                    let before = QueryKind::Terms {
                        terms,
                        require_all: false,
                        field_mask: FieldMask::All,
                        highlight: false,
                    };
                    let tail_prefix = QueryKind::Prefix {
                        prefix: as_typed(tail),
                        field_mask: FieldMask::All,
                        highlight: false,
                        prefer_exact: true,
                    };
                    combine(Lists {
                        any: vec![before, tail_prefix, contiguous],
                        ..Lists::default()
                    })
                };
                words.push(last);
                return Read { words, ..Read::without(tree, None) };
            }
        }
        let terms = words.iter().map(|w| as_typed(w)).collect();
        let (require_all, field_mask) = (default_and, FieldMask::All);
        let tree = QueryKind::Terms { terms, require_all, field_mask, highlight: false };
        return Read { words, ..Read::without(tree, None) };
    }
    let mut lexer =
        Lexer { text, at: 0, names, pieces: Vec::new(), has_more: false, first_note: None };
    lexer.run();
    if lexer.has_more {
        return Read::refused(format!(
            "invalid search: its text has more than {MOST_PIECES} words and signs"
        ));
    }
    let Lexer { mut pieces, first_note, .. } = lexer;

    let mut reader = Reader {
        lists: Vec::new(),
        excluded: None,
        fields: Vec::new(),
        first_note,
        words: Vec::new(),
        default_and,
    };
    if let ([piece], true, false) = (&pieces[..], direct, prefix_last_term) {
        if let Some(tree) = reader.single(piece) {
            let Reader { first_note: note, words, .. } = reader;
            return Read { note, words, ..Read::without(tree, None) };
        }
    }

    let is_field = |p: &Piece<'_>| matches!(p.sign, Sign::Fields(_));
    let no_words = pieces.iter().all(is_field);
    let is_too_deep = pair_brackets(&mut pieces, &mut reader.first_note) > MOST_BRACKETS;
    if is_too_deep {
        return Read::without(too_deep(), None);
    }
    reader.lists.push(List::new(FieldMask::All, None, text, default_and));
    let last_piece = pieces.len().saturating_sub(1);
    for (idx, piece) in pieces.iter().enumerate() {
        let prefix_end = (prefix_last_term && idx == last_piece).then_some(text_end);
        reader.take(piece, prefix_end);
    }
    reader.end();
    if let Some(field) = reader.fields.iter().find(|f| !f.1).map(|f| f.0) {
        reader.note(field, "there is nothing to search for in the field; add a word");
    }
    let mut whole = reader.lists.remove(0);
    let mut exclude_terms = Vec::new();
    let everything = no_words || !whole.none.is_empty();
    whole.none.retain_mut(|item| match item {
        Item::Words { words, fields: FieldMask::All, .. } => {
            exclude_terms.append(words);
            false
        }
        _ => true,
    });
    let field_mask = whole.fields;
    let tree = finish(whole).unwrap_or_else(|| {
        if everything {
            return QueryKind::MatchAll;
        }
        reader.note(text.trim(), "it has no word to search for");
        let (terms, require_all) = (Vec::new(), false);
        QueryKind::Terms { terms, require_all, field_mask, highlight: false }
    });
    let Reader { first_note: note, words, .. } = reader;
    Read { tree, exclude_terms, note, words, last_fields: field_mask, refused: None }
}

/// Takes out the brackets without a partner, and says how deep the others go.
fn pair_brackets<'q>(pieces: &mut Vec<Piece<'q>>, first_note: &mut Option<Note<'q>>) -> usize {
    // For each open one, how deep those in it go.
    let mut open: Vec<(usize, usize)> = Vec::new();
    let mut paired = vec![false; pieces.len()];
    let mut deepest = 0;
    for (i, piece) in pieces.iter().enumerate() {
        match piece.sign {
            Sign::Open => open.push((i, 0)),
            Sign::Close => {
                if let Some((first, inner)) = open.pop() {
                    (paired[first], paired[i]) = (true, true);
                    deepest = deepest.max(inner + 1);
                    if let Some(around) = open.last_mut() {
                        around.1 = around.1.max(inner + 1);
                    }
                }
            }
            _ => paired[i] = true,
        }
    }
    let mut paired = paired.into_iter();
    pieces.retain(|piece| {
        let keeps = paired.next() == Some(true);
        if !keeps {
            keep(first_note, piece.text, || NO_PARTNER);
        }
        keeps
    });
    deepest
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::combined::{depth, text_of};
    use crate::doc::ParsedSearchRequest;
    use crate::{DocMapper, IndexSchema};
    use std::time::{Duration, Instant};

    /// The tree as text: `[a b]` for any of the words, `[a & b]` for all, and for a group
    /// `(all: ... any: ... none: ... prefer: ...)`.
    fn show(query: &QueryKind) -> String {
        let QueryKind::Combined { all, any, none, prefer, .. } = query else {
            let text = text_of(query).replace(" AND ", " & ");
            let is_list = matches!(query, QueryKind::Terms { .. });
            return if is_list { format!("[{text}]") } else { text };
        };
        let lists = [("all", all), ("any", any), ("none", none), ("prefer", prefer)];
        let lists = lists.into_iter().filter(|(_, list)| !list.is_empty()).map(|(name, list)| {
            format!("{name}: {}", list.iter().map(show).collect::<Vec<_>>().join(", "))
        });
        format!("({})", lists.collect::<Vec<_>>().join("; "))
    }

    /// The tree and the words that are left out of all results.
    fn shown(text: &str) -> String {
        let read = read(text, &BuiltIn);
        let words = read.exclude_terms.iter().flat_map(|w| [" -", w]);
        words.fold(show(&read.tree), |out, piece| out + piece)
    }

    fn check(query: &str, mapper: &DocMapper) -> Result<(), String> {
        let ask = |strict_syntax| {
            let query = query.to_owned();
            ParsedSearchRequest { query, strict_syntax, ..ParsedSearchRequest::default() }
                .into_search_request(mapper)
        };
        assert!(ask(false).is_ok(), "{query}: refused without the option");
        ask(true).map(|_| ())
    }

    /// The note is what `strict_syntax` refuses a text with.
    #[test]
    fn a_text_that_is_read_directly_is_read_as_with_the_lists() {
        let plain = [
            "mug",
            "Red",
            "e.g",
            "caf\u{e9}",
            "cafe\u{301}",
            "\u{301}",
            "\u{4e2d}\u{6587}",
            "and",
            "title",
            ",",
            "...",
            "'",
            "f/x",
            "10",
            " ",
            " ",
            "\u{a0}",
        ];
        let signs = [
            "AND",
            "OR",
            "NOT",
            "*",
            "*",
            "~",
            "~1",
            "~3",
            "\"",
            "\"",
            "\"red mug\"",
            "\"*ed mu*\"",
            "-",
            "|",
            "(",
            ")",
            "@",
            "@title ",
            "@name ",
            "@(title,code) ",
            "title:",
            "name:",
            "()",
        ];
        let schema = r#"{"fields":{"name":"title","sku":"code","about":"html"}}"#;
        let own = DocMapper::new(&serde_json::from_str(schema).unwrap());
        let mut seed = std::env::var("SEED").map_or(7, |s| s.parse::<u64>().unwrap());
        let mut below = |n: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            (seed >> 33) as usize % n
        };
        let (mut of_words, mut single) = (0, 0);
        for _ in 0..200_000 {
            let odds = [0, 4, 2][below(3)];
            let mut text = String::new();
            for _ in 0..=below(6) {
                let from = if odds > 0 && below(odds) == 0 { &signs[..] } else { &plain[..] };
                text += from[below(from.len())];
            }
            let names: &dyn FieldNames = if below(2) == 0 { &BuiltIn } else { &own };
            let default_and = below(2) == 0;
            let prefix_last_term = below(2) == 0;
            let said = |direct| {
                let Read { tree, exclude_terms, note, words, last_fields, refused } =
                    read_by(&text, names, direct, default_and, prefix_last_term);
                let note = note.map(|note| note.error(&text));
                format!("{tree:?} {exclude_terms:?} {note:?} {words:?} {last_fields:?} {refused:?}")
            };
            assert_eq!(
                said(true),
                said(false),
                "{text} (default_and={default_and}, prefix_last_term={prefix_last_term})"
            );
            if plain_words(&text).is_some() {
                of_words += 1;
            } else if !text.trim().contains(' ') {
                single += 1;
            }
        }
        assert!(of_words > 60_000 && single > 30_000, "{of_words} {single}");
    }

    #[test]
    fn what_the_guide_shows_is_read_as_it_says() {
        let mapper = DocMapper::new(&IndexSchema::default());
        for (text, tree) in [
            ("\"paid leave\" AND california", "(all: \"paid leave\", [california])"),
            ("\"paid leave\" california", "(all: \"paid leave\"; prefer: [california])"),
            (
                "california \"paid leave\" nurse",
                "(all: \"paid leave\"; prefer: [california nurse])",
            ),
            ("\"paid leave\" OR \"sick leave\"", "(any: \"paid leave\", \"sick leave\")"),
            ("\"paid leave\" \"sick leave\"", "(all: \"paid leave\", \"sick leave\")"),
            ("(nurse OR doctor) AND california", "(all: [nurse doctor], [california])"),
            ("nurse OR doctor AND california", "(any: [nurse], [doctor & california])"),
            (
                "nurse OR doctor intern AND california",
                "(any: [nurse], [doctor & intern & california])",
            ),
            ("a b OR c AND d", "(any: [a b], [c & d])"),
            ("\"paid leave\" AND over* AND NOT texas", "(all: \"paid leave\", over*) -texas"),
            ("handbok~1 AND *ueen*", "(all: handbok~1, *ueen*)"),
            (
                "handbook -\"old draft\" -(memo form)",
                "(any: [handbook]; none: \"old draft\") -memo -form",
            ),
            ("handbook -(memo form)", "[handbook] -memo -form"),
            ("-(memo form) handbook NOT (old draft)", "[handbook] -memo -form -old -draft"),
            ("\"paid leave\" -\"e-mail\"", "(all: \"paid leave\"; none: \"e mail\")"),
            ("\"paid leave\" -\"mail\" -x", "\"paid leave\" -mail -x"),
            ("handbook -draf* -(memo form)", "(any: [handbook]; none: draf*) -memo -form"),
            (
                "@title handbook AND @body california",
                "(all: [@title handbook], [@body california])",
            ),
            ("@title red @body mug", "(any: [@title red], [@body mug])"),
            ("overtime AND california policy", "[overtime & california & policy]"),
            ("nurse OR doctor intern", "[nurse doctor intern]"),
            ("*health* *care*", "*health* & *care*"),
            ("*health* california", "(all: *health*; prefer: [california])"),
            ("red mu*", "(any: [red], mu*)"),
            ("mu* -blue", "mu* -blue"),
            ("handbok~1 california", "(any: handbok~1, [california])"),
            (
                "(\"paid leave\" OR \"sick leave\") california",
                "(all: (any: \"paid leave\", \"sick leave\"); prefer: [california])",
            ),
            ("(red OR blue) mug* tin", "(any: [red blue tin], mug*)"),
            ("nurse OR (doctor -intern)", "(any: [nurse], (any: [doctor]; none: [intern]))"),
            (
                "@title (red OR \"blue mug\") AND @(title,heading,code,body) tin",
                "(all: (any: [@title red], @title \"blue mug\"), [tin])",
            ),
            ("@heading section AND @body detail", "(all: [@heading section], [@body detail])"),
            ("(@title red OR tin*) AND mug", "(all: (any: [@title red], @title tin*), [mug])"),
            ("mug* AND -(@title draft)", "(all: mug*; none: [@title draft])"),
            ("@title mug* -draft", "@title mug* -draft"),
            ("-\"old draft\" -old", "(none: \"old draft\") -old"),
            ("e-mail AND policy", "[e & mail & policy]"),
            ("x* AND e-mail", "(all: x*, [e & mail])"),
            ("x* AND (e-mail)", "(all: x*, [e mail])"),
            ("(\"a b\"~3), (c* OR d)", "(all: \"a b\"~3; prefer: (any: c*, [d]))"),
            ("a* OR a* OR b", "(any: a*, [b])"),
            ("((a* AND ((b))))", "(all: a*, [b])"),
            ("\"*foo bar*\"", "\"*foo bar*\""),
            ("\" *Foo-mid Bar* \"~2 -red", "\"*foo mid bar*\"~2 -red"),
            ("\"foo bar*\"", "\"foo bar*\""),
            ("\"*foo bar\"", "\"*foo bar\""),
            ("\"*foo*\"", "*foo*"),
            ("\"foo*\"", "foo*"),
            ("\"*foo\"", "\"*foo\""),
            (
                "@title \"*foo bar*\" AND x -\"old draf*\"",
                "(all: @title \"*foo bar*\", [@title x]; none: \"old draf*\")",
            ),
            ("\"*foo bar*\" red", "(all: \"*foo bar*\"; prefer: [red])"),
            ("a* AND (b OR c -(d e*))", "(all: a*, (any: [b c]; none: [d], e*))"),
            (
                "handbook -(\"paid leave\" \"sick leave\")",
                "(any: [handbook]; none: \"paid leave\", \"sick leave\")",
            ),
            (
                "handbook -(\"paid leave\" california)",
                "(any: [handbook]; none: \"paid leave\") -california",
            ),
            ("handbook NOT (*health* *care*)", "(any: [handbook]; none: *health* | *care*)"),
            (
                "-(@title draft mem*) handbook",
                "(any: [handbook]; none: [@title draft], @title mem*)",
            ),
            ("@title (red (blue tin)) mug", "[@title red blue tin mug]"),
            ("nurse (doctor -intern)", "(any: [nurse], (any: [doctor]; none: [intern]))"),
        ] {
            assert_eq!(shown(text), tree, "{text}");
            assert_eq!(check(text, &mapper), Ok(()), "{text}");
        }
    }

    #[test]
    fn a_sign_that_makes_no_sense_is_left_out() {
        for (text, tree) in [
            ("\"paid leave\" (nurse", "(all: \"paid leave\"; prefer: [nurse])"),
            ("a* paid) :)", "(any: a*, [paid])"),
            ("(paid leave", "[paid leave]"),
            ("word(s) f(x)", "[word s f x]"),
            ("5\" pipe 10\" valve", "[5 pipe 10 valve]"),
            ("AND california", "[california]"),
            ("paid AND", "[paid]"),
            ("a AND OR b", "[a b]"),
            ("a* AND () \"\" b", "(all: a*, [b])"),
            ("@nosuchfield mug", "[nosuchfield mug]"),
            ("mug @nosuchfield*", "[mug nosuchfield]"),
            ("shoes (red blue)", "[shoes red blue]"),
            ("shoes -(red blue", "[shoes blue] -red"),
            ("\"a b\" -c\"d\"", "\"a b\" -c -d"),
            ("*a* mug", "[a mug]"),
            ("mug *", "[mug]"),
            ("*mug", "[mug]"),
            ("mug~3", "mug~2"),
            ("mug~x", "[mug x]"),
            ("a - b", "[a b]"),
            ("a -- b* NOT", "(any: [a], b*)"),
            ("a* --b", "a* -b"),
            ("\"open quote", "[open quote]"),
            ("\"*foo* bar\"", "\"*foo bar\""),
            ("\"foo * bar\"", "\"foo bar\""),
            ("\"*a*\"", "\"a\""),
            ("?!", "[]"),
            ("()", "[]"),
            ("-", "[]"),
            ("\"\"", "[]"),
            ("\"\" -tea", "* -tea"),
            ("* *", "*"),
            ("@title", "*"),
            ("mug* @title", "mug*"),
            ("a* AND -b OR c", "(any: a*, [c]) -b"),
            ("“paid leave”", "[paid leave]"),
            ("-x AND e-mail OR a*", "(any: [e & mail], a*) -x"),
            // A bracket without a partner is passed over by itself.
            ("handbook -(draft memo) (extra", "[handbook extra] -draft -memo"),
            ("handbook -(draft memo))", "[handbook] -draft -memo"),
            ("c|(d -(a b)", "[c d] -a -b"),
            ("c|(d OR (a -b)", "(any: [c d], (any: [a]; none: [b]))"),
            ("a AND -(b c) f(x))", "[a & f & x] -b -c"),
            ("(red OR mug)(tin)", "[red mug tin]"),
            // In excluded brackets each word is left out, whatever stands around it.
            ("handbook -(draft AND memo|old)", "[handbook] -draft -memo -old"),
            (
                "handbook -(draft -final (old NOT \"a b\"))",
                "(any: [handbook]; none: \"a b\") -draft -final -old",
            ),
            ("red -((mug -blue) tin)", "[red] -mug -blue -tin"),
            ("mug -(old @title draft)", "[mug] -old -draft"),
            ("mug -(*)", "[mug]"),
            ("mug -? blue", "[mug blue]"),
        ] {
            assert_eq!(shown(text), tree, "{text}");
        }
    }

    #[test]
    fn simple_searches_pass() {
        let mapper = DocMapper::new(&IndexSchema::default());
        for query in [
            "",
            "*",
            "* -blue",
            "mug",
            "enamel mug",
            "family | leave",
            "family|leave",
            "family OR leave",
            "overtime AND california",
            "a AND NOT b",
            "-a AND b",
            "a OR b -c",
            "@(title,heading,code,body) mug",
            "@heading mug",
            "@title body (x)",
            "family -overtime",
            "-overtime",
            "policy NOT draft",
            "this and that or not",
            "@title mug",
            "@title_and_code mug",
            "@(title,code) mug",
            "@(title, code) *ueen*",
            "\"paid family leave\"",
            "\"family leave\"~3",
            "\"family leave\"~32 -draft NOT old",
            "@body \"red mug\" -blue",
            "pol*",
            "@title pol*",
            "*ueen*",
            "*overtime*|*wage*",
            "*ab* OR *cd*",
            "*ab* *cd* -blue",
            "*ab* AND *cd*",
            "atendance~1",
            "atendance~2",
            "~atendance",
            "e-mail (draft) 50% me@example.com",
            "shoes f(x) word(s), (red blue), mug",
            "handbook -(staff memo)",
            "pre- and post? AND leave",
            "note:mug -e-mail",
            "\"10~20 mg\"",
            "\"2024~2025\"",
            "\"paid leave\", final",
            "(\"paid leave\", final).",
            "\"paid leave\" AND (-draft)",
            "\"paid leave\" OR (-draft)",
            "\"paid leave\" (nurse -draft)",
        ] {
            assert_eq!(check(query, &mapper), Ok(()), "{query}");
        }
    }

    #[test]
    fn a_sign_without_its_effect_is_refused_with_its_place() {
        let mapper = DocMapper::new(&IndexSchema::default());
        for (query, piece, at, why) in [
            ("@titel backpack", "titel", 2, "did you mean `@title`?"),
            ("@price mug", "price", 2, "are title, code, text, heading, body"),
            ("@(title,cod) mug", "cod", 9, "did you mean `@code`?"),
            ("mug @(title,cod) red", "cod", 13, "did you mean `@code`?"),
            ("@(title mug", "@(title mug", 1, "no `)`"),
            ("@() mug", "@() mug", 1, "needs the name"),
            ("@title,code mug", "title,code", 2, "in parentheses"),
            ("@title, mug", "title,", 2, "in parentheses"),
            ("@(title, body) mug", "title, body", 3, "together, or in all"),
            ("@(title, heading) mug", "title, heading", 3, "together, or in all"),
            ("@(code,body) mug", "code,body", 3, "together, or in all"),
            ("@title", "@title", 1, "nothing to search for"),
            ("mug @title", "@title", 5, "nothing to search for"),
            ("(red @title) mug*", "@title", 6, "nothing to search for"),
            ("red title:mug", "title:mug", 5, "start with `@title`"),
            ("CODE:123", "CODE:123", 1, "start with `@code`"),
            ("mug -title:draft", "title:draft", 6, "start with `@title`"),
            ("(title:draft) mug", "title:draft", 2, "start with `@title`"),
            ("mug -@title red", "@title", 6, "`-(@title draft)`"),
            ("mug NOT @title red", "@title", 9, "`-(@title draft)`"),
            ("mug* AND NOT @body red", "@body", 14, "`-(@title draft)`"),
            ("@title -draft", "@title", 1, "`-(@title draft)`"),
            ("@title NOT draft", "@title", 1, "`-(@title draft)`"),
            ("handbook @title -(draft)", "@title", 10, "`-(@title draft)`"),
            ("mug OR (@title -draft)", "@title", 9, "`-(@title draft)`"),
            ("@title (-draft)", "@title", 1, "`-(@title draft)`"),
            ("handbook AND @title ?", "AND", 10, "a word after it"),
            ("handbook @title ?", "@title", 10, "nothing to search for"),
            ("a -(b AND c)", "AND", 7, "of which each is left out"),
            ("a -(b|c)", "|", 6, "of which each is left out"),
            ("a -(b -c)", "-", 7, "of which each is left out"),
            ("a -(b (c))", "(", 7, "of which each is left out"),
            ("a -(b @title c)", "@title", 7, "of which each is left out"),
            ("a -(b *)", "*", 7, "of which each is left out"),
            ("a -(?)", "(", 4, "nothing in the parentheses"),
            ("a --b", "-", 4, "two in a row"),
            ("a NOT -b", "-", 7, "two in a row"),
            ("a b (?)", "(", 5, "nothing in the parentheses"),
            ("a AND ?", "AND", 3, "a word after it"),
            ("@title (@body mug)", "@title", 1, "nothing to search for"),
            ("? OR a", "OR", 3, "both sides"),
            ("a (*)", "(", 3, "before excluded words"),
            ("(paid leave", "(", 1, "no partner"),
            ("paid :)", ")", 7, "no partner"),
            ("overtime|(paid", "(", 10, "no partner"),
            ("handbook -(staff", "(", 11, "no partner"),
            ("f(x leave", "f(x", 1, "no partner"),
            ("a AND b -c d OR e", "-", 9, "beside AND and OR"),
            ("(red mug* )\"", "\"", 12, "behind a parenthesis"),
            ("(red OR mug)\"", "\"", 13, "behind a parenthesis"),
            ("(red OR mug)*", "*", 13, "behind a parenthesis"),
            ("(red OR mug)~", "~", 13, "behind a parenthesis"),
            ("(red OR mug)@", "@", 13, "behind a parenthesis"),
            ("(red OR mug)-", "-", 13, "behind a parenthesis"),
            ("(red OR mug)(tin)", "(", 1, "no partner"),
            ("(red OR mug* )(blue OR tin)", ")(blue", 14, "a space behind the parenthesis"),
            ("(red OR \"blue mug\"x)", "x)", 19, "a space behind the phrase"),
            ("\"red mug\" -5\" -a\"b\"c", "\"", 13, "no partner"),
            ("\"backpack", "\"backpack", 1, "no partner"),
            ("für 5\" mug", "\"", 6, "no partner"),
            ("\"*foo* bar\"", "\"*foo* bar\"", 1, "in quotes, `*` works at the start"),
            ("@title \"foo * bar*\" -red", "\"foo * bar*\"", 8, "`\"*foo bar*\"`"),
            ("mug -\"old* draft\"", "\"old* draft\"", 6, "in quotes, `*` works"),
            ("\"**foo bar\"", "\"**foo bar\"", 1, "in quotes, `*` works"),
            ("\"foo bar *\"", "\"foo bar *\"", 1, "in quotes, `*` works"),
            ("\"foo~1 bar\"", "foo~1", 2, "in quotes, `~` looks for no typos"),
            ("mug -\"old draft~2.\"", "draft~2", 11, "`\"foo bar\"~3`"),
            ("\"red ~mgu\" pot", "~mgu", 6, "looks for no typos"),
            ("\"*foo ba~\"", "ba~", 7, "looks for no typos"),
            ("\"*a*\"", "\"*a*\"", 1, "two letters or more"),
            ("\"red mug\"~40", "~40", 10, "up to 32"),
            ("\"red mug\" NOT", "NOT", 11, "a word after it"),
            ("backpack AND", "AND", 10, "a word after it"),
            ("OR backpack", "OR", 1, "both sides"),
            ("a AND OR b", "OR", 7, "both sides"),
            ("a|", "|", 2, "a word after it"),
            ("a || b", "|", 4, "both sides"),
            ("a NOT NOT b", "NOT", 7, "two in a row"),
            ("(a* OR b c", "(", 1, "no partner"),
            ("(red OR mug", "(", 1, "no partner"),
            ("red AND mug)", ")", 12, "no partner"),
            ("a* OR b) c", ")", 8, "no partner"),
            ("a* ()", "(", 4, "nothing in the parentheses"),
            ("mug - blue", "-", 5, "right before it"),
            ("\"red mug\" -!", "!", 12, "no word to exclude"),
            ("backpack~3", "backpack~3", 1, "`word~1` or `word~2`"),
            ("backpack~", "backpack~", 1, "`word~1` or `word~2`"),
            ("a|-b", "-", 3, "put it at the end"),
            ("-a|b", "|", 3, "put it at the end"),
            ("a OR NOT b", "NOT", 6, "put it at the end"),
            ("a* OR b AND NOT c", "NOT", 13, "beside AND and OR"),
            ("e-mail~1", "e-mail~1", 1, "letters and digits only"),
            ("*e-ma*", "*e-ma*", 1, "letters and digits only"),
            ("*a*", "*a*", 1, "two letters or more"),
            ("*ab* *c*", "*c*", 6, "two letters or more"),
            ("*mug", "*mug", 1, "`*mug*`"),
            ("mug *", "*", 5, "before excluded words"),
            ("\"?\" mug", "\"?\"", 1, "no word to search for"),
            ("?!", "?!", 1, "no word"),
            ("\"paid leave\" (-draft)", "(", 14, "does nothing"),
            ("*and* (-draft)", "(", 7, "does nothing"),
            ("\"paid leave\" (* -draft)", "(", 14, "does nothing"),
            ("((* -draft) -red) \"a b\"", "(", 1, "does nothing"),
            ("((-draft)) (x \"a b\")", "(", 1, "does nothing"),
            ("@title *", "@title", 1, "nothing to search for"),
            ("@title (* -draft)", "@title", 1, "`-(@title draft)`"),
            ("\"mug\"~3", "\"mug\"~3", 1, "no words in between"),
            ("red -\"*mug*\"~3", "\"*mug*\"~3", 6, "no words in between"),
            ("* *", "*", 3, "one `*`"),
            ("(*) * -red", "*", 5, "one `*`"),
            ("\"paid leave\"final", "final", 13, "a space behind the phrase"),
            ("@(title,) mug", "title,", 3, "missing"),
            ("@(title, ,code) mug", "title, ,code", 3, "missing"),
        ] {
            let error = check(query, &mapper).expect_err(query);
            let start = format!("invalid search: `{piece}` at character {at}: ");
            assert!(error.starts_with(&start) && error.contains(why), "{query}: {error}");
        }
    }

    #[test]
    fn fields_have_the_names_of_the_caller() {
        let schema = r#"{"fields":{"name":"title","sku":"code","about":"html"}}"#;
        let mapper = DocMapper::new(&serde_json::from_str(schema).unwrap());
        for (query, tree) in [
            ("@name mug", "[@title mug]"),
            ("@sku mug", "[@code mug]"),
            ("@(name,code) mug", "[@(title,code) mug]"),
            ("@title mug", "[@title mug]"),
            ("@about mug", "[@body mug]"),
            ("@text mug", "[@body mug]"),
            ("mug AND @sku \"red tin\"", "(all: [mug], @code \"red tin\")"),
        ] {
            assert_eq!(check(query, &mapper), Ok(()), "{query}");
            assert_eq!(show(&read(query, &mapper).tree), tree, "{query}");
        }
        for (query, near) in [("@nme mug", "@name"), ("mug @(name,skv) red", "@sku")] {
            let error = check(query, &mapper).expect_err(query);
            assert!(error.ends_with(&format!("did you mean `{near}`?")), "{error}");
        }
        assert!(check("Name:mug", &mapper).unwrap_err().ends_with("start with `@name`"));
        assert!(check("@(name,about) mug", &mapper).is_err());
        assert!(check("@(sku,about) mug", &mapper).is_err());
        // The index does not know which of two codes has a word.
        let schema = r#"{"fields":{"name":"title","sku":"code","maker":"code"}}"#;
        let mapper = DocMapper::new(&serde_json::from_str(schema).unwrap());
        assert_eq!(check("@code mug", &mapper), Ok(()));
        for query in ["@sku mug", "@(name,maker) mug", "@Name mug", "@body mug"] {
            assert!(check(query, &mapper).is_err(), "{query}");
        }
    }

    /// Searches that need no group are the same requests as before there were groups. The rules here
    /// are those of that time, written once more.
    #[test]
    fn a_search_without_groups_has_a_kind_of_its_own() {
        const PIECES: [&str; 12] =
            ["a", "b-c", "-d", "-e-i", "-(g)", "NOT", "AND", "OR", "|", "f(x)", "(h)", "*hi*"];
        let mapper = DocMapper::new(&IndexSchema::default());
        let mut passed = 0;
        for n in 0..PIECES.len().pow(5) {
            let mut left = n;
            let picked = std::iter::repeat_with(|| {
                let piece = PIECES[left % PIECES.len()];
                left /= PIECES.len();
                piece
            });
            let text = picked.take(5).collect::<Vec<_>>().join(" ");
            // Shorter ones too: `a` first is as good as nothing before `AND`, so cut there.
            let text = text.strip_prefix("a a ").unwrap_or(&text);
            let signs = |of: &[&str]| text.split(' ').any(|t| of.contains(&t));
            let (and, or, part) = (signs(&["AND"]), signs(&["OR", "|"]), signs(&["*hi*"]));
            let words = signs(&["a", "b-c", "f(x)", "(h)"]);
            // These have groups, or two kinds of parts.
            if (and && or) || (part && (words || text.contains("NOT *"))) {
                continue;
            }
            let query = text.to_owned();
            let asked = ParsedSearchRequest {
                query,
                strict_syntax: true,
                ..ParsedSearchRequest::default()
            };
            let Ok(req) = asked.into_search_request(&mapper) else { continue };
            passed += 1;
            let (mut found, mut excluded, mut not) = (Vec::new(), Vec::new(), false);
            for piece in text.split(' ') {
                match piece {
                    "NOT" => not = true,
                    "AND" | "OR" | "|" => assert!(!not, "{text}"),
                    _ => {
                        let out = std::mem::take(&mut not) || piece.starts_with('-');
                        let list = if out { &mut excluded } else { &mut found };
                        list.extend(crate::analyzer::words(piece).map(str::to_owned));
                    }
                }
            }
            assert_eq!(req.exclude_terms, excluded, "{text}");
            match req.query {
                QueryKind::Terms { terms, require_all, .. } => {
                    assert_eq!((terms, require_all), (found, and), "{text}");
                }
                QueryKind::Infix { needle, .. } => {
                    assert_eq!((needle.as_str(), part), ("hi", true));
                }
                QueryKind::MatchAll => assert_eq!(found, [""; 0], "{text}"),
                other => panic!("{text}: {other:?}"),
            }
        }
        assert!(passed > 10_000, "{passed}");
    }

    /// Whatever is typed, reading it ends and gives a search that the engine takes or is too large.
    #[test]
    fn any_text_is_a_search() {
        const PIECES: [&str; 34] = [
            "a",
            "é",
            "日本",
            "ß",
            "ﬁ",
            "\u{301}",
            "\u{200d}",
            "👩",
            "(",
            ")",
            "\"",
            "“",
            "-",
            "~",
            "*",
            "|",
            "@",
            ",",
            ":",
            " ",
            "\t",
            "\u{a0}",
            " AND ",
            " OR ",
            " NOT ",
            "@title",
            "@(",
            "@(title,",
            "~1",
            "~99999999999",
            "\0",
            "x*",
            "*xy*",
            "\"p q\"",
        ];
        let mapper = DocMapper::new(&IndexSchema::default());
        let mut state = 11u64;
        let mut next = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 8) as usize % n
        };
        for _ in 0..200_000 {
            let text: String = (0..next(14)).map(|_| PIECES[next(PIECES.len())]).collect();
            let asked = |strict_syntax| ParsedSearchRequest {
                query: text.clone(),
                strict_syntax,
                ..ParsedSearchRequest::default()
            };
            assert!(asked(false).into_search_request(&mapper).is_ok(), "{text:?}");
            let _ = asked(true).into_search_request(&mapper);
        }
    }

    /// Signs that open something and never close it must not be looked for again and again.
    #[test]
    fn a_long_text_of_signs_is_read_in_one_pass() {
        for (start, piece, end) in [
            ("", "( ", ""),
            ("", ") ", ""),
            ("", "(", ""),
            ("", "\" ", ""),
            ("x ", "@( ", ""),
            ("x ", "@nope ", ""),
            ("x ", "@(", ")"),
            ("", "@a|", "b"),
            ("a* AND ", "@nope|", "@title b"),
            ("x ", "@(nope ", ")"),
            ("x ", "@(nope,", ") mug"),
            ("x OR ", "(a* OR ", ""),
            ("", "-(", ""),
            ("x OR y ", "-(", ""),
            ("x OR y ", "(b ", ""),
            ("a|", "(", "b"),
            ("x -(", "(b ", ""),
            ("x -(", "b ", ")"),
            ("", "f(x)", ""),
            ("", "(x", ""),
            ("", ")x", ""),
            ("", "x)", ""),
            ("a* ", "(b* ) ", ""),
            ("\"a b\" ", "-c* ", ""),
            ("", "a* AND ", "b"),
            ("*ab* ", "*cd* ", ""),
            ("", "-", "x"),
            ("", "~", ""),
            ("", "*", ""),
            ("a", "|", "b"),
        ] {
            let times = (MAX_QUERY_BYTES - start.len() - end.len()) / piece.len();
            let text = format!("{start}{}{end}", piece.repeat(times));
            let started = Instant::now();
            read(&text, &BuiltIn);
            let took = started.elapsed();
            assert!(took < Duration::from_secs(5), "{piece:?}: {took:?}");
        }
        let text = format!("a|{}{}", "(".repeat(8_190), "b".repeat(250_000));
        let started = Instant::now();
        read(&text, &BuiltIn);
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        for (open, close) in [("(", ")"), ("(a* OR ", ")"), ("-(a* AND ", " b*)")] {
            let text = format!("x* {}y*{}", open.repeat(1000), close.repeat(1000));
            let started = Instant::now();
            let read = read(&text, &BuiltIn);
            assert!(started.elapsed() < Duration::from_secs(5), "{open:?}");
            assert!(depth(&read.tree) > crate::combined::MAX_DEPTH, "{open:?}");
        }
    }

    /// A random search with its spaces as `gap` gives them, where a space makes no difference: around `|`
    /// and inside brackets. Between them stand words, patterns and phrases, some left out.
    fn typed(
        next: &mut impl FnMut(usize) -> usize,
        gap: &mut dyn FnMut() -> bool,
        deep: usize,
    ) -> String {
        const PARTS: [&str; 9] =
            ["red", "mug", "red", "blue", "mu*", "*lu*", "\"red mug\"", "mgu~1", "tin"];
        const JOINS: [&str; 5] = [" ", " ", "|", " AND ", " OR "];
        let space = |yes: bool| if yes { " " } else { "" };
        let join = JOINS[next(JOINS.len())];
        let mut out = String::new();
        for i in 0..=next(3) {
            if i > 0 && join == "|" {
                let (before, after) = (gap(), gap());
                out = out + space(before) + "|" + space(after);
            } else if i > 0 {
                out += join;
            }
            if deep < 2 && next(3) == 0 {
                let inner = typed(next, gap, deep + 1);
                let (first, last) = (gap(), gap());
                out = out + "(" + space(first) + &inner + space(last) + ")";
            } else {
                out += PARTS[next(PARTS.len())];
            }
        }
        for _ in 0..next(3).saturating_sub(1) {
            let sign = ["-", "NOT "][next(2)];
            out = out + [" ", " AND "][usize::from(join == " AND ")] + sign;
            if deep < 2 && next(2) == 0 {
                let inner = typed(next, gap, deep + 1);
                let (first, last) = (gap(), gap());
                out = out + "(" + space(first) + &inner + space(last) + ")";
            } else {
                out += PARTS[next(PARTS.len())];
            }
        }
        out
    }

    /// Whether a search made of the parts of `typed` finds a document with these of `red`, `mug`, `blue`,
    /// `tin` and `"red mug"`.
    fn finds(query: &QueryKind, has: &impl Fn(&str) -> bool) -> bool {
        let is = |q: &QueryKind| finds(q, has);
        match query {
            QueryKind::MatchAll => true,
            QueryKind::Terms { terms, require_all: true, .. } => {
                !terms.is_empty() && terms.iter().all(|t| has(t))
            }
            QueryKind::Terms { terms, .. } => terms.iter().any(|t| has(t)),
            QueryKind::Phrase { .. } => has("red mug"),
            QueryKind::Prefix { .. } | QueryKind::Fuzzy { .. } => has("mug"),
            QueryKind::Infix { .. } | QueryKind::InfixTerms { .. } => has("blue"),
            QueryKind::Combined { all, any, none, .. } => {
                all.iter().all(is) && (any.is_empty() || any.iter().any(is)) && !none.iter().any(is)
            }
        }
    }

    /// Which of all such documents a text finds.
    fn found(text: &str) -> Vec<usize> {
        let read = read(text, &BuiltIn);
        let words = ["red", "mug", "blue", "tin", "red mug"];
        let is_found = |doc: &usize| {
            let has =
                |w: &str| words.iter().zip(0..).any(|(have, i)| *have == w && doc >> i & 1 == 1);
            finds(&read.tree, &has) && !read.exclude_terms.iter().any(|t| has(t))
        };
        (0..1 << words.len()).filter(is_found).collect()
    }

    #[test]
    fn spaces_around_a_sign_change_nothing() {
        let mapper = DocMapper::new(&IndexSchema::default());
        for same in [
            ["handbook -(draft memo)", "handbook -( draft memo )", "handbook NOT (draft memo)"],
            ["a NOT (b c)", "a NOT ( b c )", "a -(b c)"],
            ["(a|b) c*", "( a | b ) c*", "(a OR b) c*"],
            ["a (b -(c))", "a ( b -( c ) )", "a (b -c)"],
            ["(a -(b c)) d", "( a NOT ( b c ) ) d", "(a -b -c) d"],
        ] {
            for text in same {
                assert_eq!(shown(text), shown(same[2]), "{text}");
                assert_eq!(check(text, &mapper), Ok(()), "{text}");
            }
        }
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut compared = 0;
        for _ in 0..60_000 {
            let seed = state;
            let mut texts = Vec::new();
            // The same search with all spaces, with none, and with some.
            for kind in 0..3 {
                state = seed;
                let mut next = |n: usize| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    (state >> 8) as usize % n
                };
                let mut some = seed;
                let mut gap = || {
                    some = some.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    kind == 0 || kind == 2 && some >> 40 & 1 == 1
                };
                texts.push(typed(&mut next, &mut gap, 0));
            }
            if check(&texts[0], &mapper).is_err() {
                assert!(texts.iter().all(|t| check(t, &mapper).is_err()), "{texts:?}");
                continue;
            }
            compared += 1;
            for text in &texts[1..] {
                assert_eq!(found(text), found(&texts[0]), "{text} {}", texts[0]);
                assert_eq!(check(text, &mapper), Ok(()), "{text}");
            }
        }
        assert!(compared > 20_000, "{compared}");
    }

    #[test]
    fn default_operator_and_requires_all_words_and_splits() {
        let found_and = |text: &str| {
            let read = read_with(text, &BuiltIn, true, false);
            let words = ["red", "mug", "blue", "tin", "red mug"];
            let is_found = |doc: &usize| {
                let has = |w: &str| {
                    words.iter().zip(0..).any(|(have, i)| *have == w && doc >> i & 1 == 1)
                };
                finds(&read.tree, &has) && !read.exclude_terms.iter().any(|t| has(t))
            };
            (0..1 << words.len()).filter(is_found).collect::<Vec<_>>()
        };

        // Whitespace and punctuation-split tokens both require every word.
        assert_eq!(found_and("red mug"), found("red AND mug"));
        assert_eq!(found_and("red-mug"), found("red AND mug"));
        assert_eq!(found_and("red/mug"), found("red AND mug"));
        assert_eq!(found_and("red-mug OR blue"), found("(red AND mug) OR blue"));
        assert_eq!(found_and("red mug OR blue tin"), found("(red AND mug) OR (blue AND tin)"));
        assert_eq!(found_and("(red OR blue) mug"), found("(red OR blue) AND mug"));
        assert_eq!(found_and("(red mug) blue"), found("red AND mug AND blue"));
        assert_eq!(found_and("\"red mug\" blue"), found("\"red mug\" AND blue"));
        assert_eq!(found_and("red mug -blue"), found("red AND mug -blue"));
        assert_eq!(found_and("red OR mug -blue"), found("red OR mug -blue"));

        // `a OR b -c` under default_and has no explicit AND, so strict_syntax allows it,
        // whereas explicit `a AND b OR c -d` is still flagged as ambiguous.
        let ok = read_with("red OR mug -blue", &BuiltIn, true, false);
        assert!(ok.note.is_none(), "{:?}", ok.note.as_ref().map(|n| (n.piece, n.why.as_ref())));
        let ambig = read_with("red AND mug OR blue -tin", &BuiltIn, true, false);
        assert!(ambig.note.is_some());

        // Open-start phrase strips possessive `'s` cleanly without emitting a stray `s` token.
        let open_poss = read("\"*ildren's shoes\"", &BuiltIn);
        assert_eq!(
            open_poss.tree,
            QueryKind::Phrase {
                terms: vec!["ildren".into(), "shoes".into()],
                slop: 0,
                cjk_cont: Vec::new(),
                open_start: true,
                open_end: false,
                field_mask: FieldMask::All,
                highlight: false,
            }
        );

        // Single-letter quoted wildcard after possessive stripping still triggers the 2-byte infix guard.
        for (q, term) in [("\"*a's*\"", "a"), ("\"*é’s*\"", "é")] {
            let r = read(q, &BuiltIn);
            assert_eq!(
                r.tree,
                QueryKind::Phrase {
                    terms: vec![term.into()],
                    slop: 0,
                    cjk_cont: Vec::new(),
                    open_start: false,
                    open_end: false,
                    field_mask: FieldMask::All,
                    highlight: false,
                },
                "{q}"
            );
            let why = r.note.as_ref().map_or("", |n| n.why.as_ref());
            assert!(why.contains("two letters or more"), "{q}: {why:?}");
        }

        // Possessive `'s` and `’s` do not require a standalone `s` under default_and.
        let poss = read_with("children's shoes", &BuiltIn, true, false);
        assert_eq!(
            poss.tree,
            QueryKind::Terms {
                terms: vec!["children".into(), "shoes".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            }
        );
    }

    #[test]
    fn prefix_last_term_rewrites_only_eligible_trailing_words() {
        let pref = |prefix: &str, field_mask: FieldMask| QueryKind::Prefix {
            prefix: prefix.into(),
            field_mask,
            highlight: false,
            prefer_exact: true,
        };
        let terms = |words: &[&str], require_all: bool, field_mask: FieldMask| QueryKind::Terms {
            terms: words.iter().map(|w| (*w).into()).collect(),
            require_all,
            field_mask,
            highlight: false,
        };

        // Single trailing word (>= 2 chars) becomes prefer_exact prefix.
        assert_eq!(read_with("bolt", &BuiltIn, false, true).tree, pref("bolt", FieldMask::All));
        assert_eq!(read_with("bolt", &BuiltIn, true, true).tree, pref("bolt", FieldMask::All));

        // Trailing space, single letter, possessive, punctuation, quotes, parens, exclusions, and
        // explicit wildcards/fuzzies are NOT rewritten.
        for untouched in [
            "bolt ",
            "blue bolt ",
            "a",
            "blue a",
            "blue é",
            "cat's",
            "bolt.",
            "\"blue bolt\"",
            "(blue bolt)",
            "blue -bolt",
            "blue NOT bolt",
            "blue bolt*",
            "blue *bolt*",
            "blue bolt~1",
        ] {
            assert_eq!(
                read_with(untouched, &BuiltIn, false, true).tree,
                read_with(untouched, &BuiltIn, false, false).tree,
                "should stay untouched: {untouched:?}"
            );
            assert_eq!(
                read_with(untouched, &BuiltIn, true, true).tree,
                read_with(untouched, &BuiltIn, true, false).tree,
                "should stay untouched (AND): {untouched:?}"
            );
        }

        // Multi-word AND / OR and punctuation-split trailing tokens preserve operator and field mask.
        assert_eq!(
            read_with("steel bolt", &BuiltIn, true, true).tree,
            QueryKind::Combined {
                all: vec![terms(&["steel"], true, FieldMask::All), pref("bolt", FieldMask::All)],
                any: vec![],
                none: vec![],
                prefer: vec![],
                highlight: false,
            }
        );
        assert_eq!(
            read_with("steel bolt", &BuiltIn, false, true).tree,
            QueryKind::Combined {
                all: vec![],
                any: vec![terms(&["steel"], false, FieldMask::All), pref("bolt", FieldMask::All)],
                none: vec![],
                prefer: vec![],
                highlight: false,
            }
        );
        assert_eq!(
            read_with("M12-10", &BuiltIn, true, true).tree,
            QueryKind::Combined {
                all: vec![terms(&["m12"], true, FieldMask::All), pref("10", FieldMask::All)],
                any: vec![],
                none: vec![],
                prefer: vec![],
                highlight: false,
            }
        );
        let titled = read_with("@title widg", &BuiltIn, false, true);
        assert_eq!(titled.tree, pref("widg", FieldMask::Title));
        assert!(titled.note.is_none());
    }
}

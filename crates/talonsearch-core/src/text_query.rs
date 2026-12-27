//! Reads the text of a search into a tree.
//!
//! People type anything, so reading never fails: a sign that makes no sense is left out, and a note
//! says which one and why. `strict_syntax` refuses a text with a note.

use crate::analyzer::{as_typed, lowercase, words};
use crate::combined::{combine, too_deep, Lists};
use crate::doc::{FieldMask, QueryKind, MAX_QUERY_BYTES, MAX_QUERY_WORDS};
use crate::fold::in_word;
use crate::mapping::closest;
use rustc_hash::FxHashSet;
use std::borrow::Cow;
use std::hash::Hash;

const OR_EXCLUDED: &str =
    "OR does not join an excluded word, which is left out of all results; put it at the end";
/// Brackets inside each other, of which most do nothing when there are so many.
const MOST_BRACKETS: usize = 32;
/// Words and signs in a text. No search that makes sense has nearly as many signs around its words.
const MOST_PIECES: usize = 8 * MAX_QUERY_WORDS;

/// The fields that a name in a text stands for.
pub(crate) trait FieldNames {
    /// `None` when no text field has the name.
    fn find(&self, name: &str) -> Option<[bool; 3]>;
    /// The names of the text fields, the caller's own among them.
    fn all(&self) -> Vec<&str>;
}

/// The names that an index has when nothing is mapped.
pub(crate) struct BuiltIn;

impl FieldNames for BuiltIn {
    fn find(&self, name: &str) -> Option<[bool; 3]> {
        let found = ["title", "code", "body"].map(|f| f.eq_ignore_ascii_case(name));
        found.contains(&true).then_some(found)
    }

    fn all(&self) -> Vec<&str> {
        vec!["code", "title", "body"]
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
    !text.is_empty() && text.chars().all(in_word)
}

const fn mask_of([title, code, body]: [bool; 3]) -> FieldMask {
    match (title, code, body) {
        (true, false, false) => FieldMask::Title,
        (false, true, false) => FieldMask::Code,
        (false, false, true) => FieldMask::Body,
        (true, true, false) => FieldMask::TitleAndCode,
        _ => FieldMask::All,
    }
}

/// What the brackets of a text are.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Brackets {
    /// Punctuation, as in `f(x)`.
    Marks,
    /// Groups, if each has a partner. If not, all are punctuation, as in `overtime|(paid`.
    Paired,
    /// The same, but only those right after a minus are groups, as in `(paid) -(leave)`.
    Excluded,
    Groups,
}

/// How to read `text`. A search as people have always typed it is words, or a phrase, or `*parts*`, and
/// excluded words, and quotes inside a word after a phrase are punctuation there. Its brackets are groups
/// only beside `AND` and `OR` and right after a minus. In a text that is more than that they always are.
fn brackets_of(text: &str, phrase_first: bool) -> Brackets {
    if text.matches('"').count() % 2 == 1 {
        return Brackets::Groups;
    }
    let (mut and, mut or, mut brackets, mut not) = (false, false, false, false);
    let mut excludes_group = false;
    let (mut words, mut signs, mut parts, mut stars) = (false, false, false, false);
    for token in text.split_whitespace() {
        and |= token == "AND";
        or |= token == "OR" || token.contains('|');
        if matches!(token, "AND" | "OR" | "NOT" | "|") {
            not = token == "NOT";
            continue;
        }
        let excluded = std::mem::take(&mut not) || token.starts_with('-');
        let bare = |t: &str| {
            t.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '@').starts_with('@')
        };
        if token.split('|').any(bare)
            || token.contains('~')
            || (!phrase_first && token.contains('"'))
        {
            return Brackets::Groups;
        }
        if excluded {
            let bare = token.trim_start_matches('-');
            if token.contains('*') || bare.starts_with('"') {
                return Brackets::Groups;
            }
            // `-(memo form)`, and `-(draft|memo)`, however they are spaced.
            excludes_group |= bare.starts_with('(');
        } else if phrase_first {
            return Brackets::Groups;
        } else {
            for piece in token.split('|').filter(|t| !t.is_empty()) {
                match piece.strip_prefix('*').map(|t| t.strip_suffix('*')) {
                    Some(Some(_)) => parts = true,
                    Some(None) if piece == "*" => stars = true,
                    _ if piece.contains('*') => return Brackets::Groups,
                    _ if piece.contains(char::is_alphanumeric) => words = true,
                    _ => signs = true,
                }
            }
        }
        let has_bracket = |t: &str| t.starts_with('(') || (t.ends_with(')') && !t.contains('('));
        brackets |= token.split('|').any(has_bracket);
    }
    let mixed = and && or || words && stars || parts && (words || signs || stars);
    if mixed || (and || or) && phrase_first {
        Brackets::Groups
    } else if (and || or) && (brackets || excludes_group) {
        Brackets::Paired
    } else if excludes_group {
        Brackets::Excluded
    } else {
        Brackets::Marks
    }
}

/// Takes out the brackets that are not right after a minus or `NOT`. All have partners.
fn keep_excluded(pieces: &mut Vec<Piece<'_>>) {
    let mut kept = Vec::new();
    let mut after_not = false;
    pieces.retain(|piece| {
        let stays = match piece.sign {
            Sign::Open => {
                kept.push(after_not);
                after_not
            }
            Sign::Close => kept.pop().unwrap_or(false),
            _ => true,
        };
        after_not = matches!(piece.sign, Sign::Not { .. });
        stays
    });
}

/// Whether a bracket has no partner.
fn has_lone_bracket(pieces: &[Piece<'_>]) -> bool {
    let mut open = 0;
    for piece in pieces {
        match piece.sign {
            Sign::Open => open += 1,
            Sign::Close if open == 0 => return true,
            Sign::Close => open -= 1,
            _ => {}
        }
    }
    open > 0
}

struct Lexer<'q, 'f> {
    text: &'q str,
    at: usize,
    names: &'f dyn FieldNames,
    /// `MOST_PIECES` at most.
    pieces: Vec<Piece<'q>>,
    has_more: bool,
    first_note: Option<Note<'q>>,
    /// Brackets, and quotes after the first phrase, are signs.
    grouped: bool,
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
                '(' if self.grouped => self.push(Sign::Open, 1),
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
        if !self.grouped && !self.pieces.iter().all(|p| matches!(p.sign, Sign::Fields(_))) {
            return false;
        }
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
            let end = if self.grouped { rest[..end].trim_end_matches(')').len() } else { end };
            (&rest[1..end], end)
        };
        if !grouped && names.contains(',') {
            let why = "several fields are written in parentheses, as in `@(title,code)`";
            self.note(names, why);
            return false;
        }
        let mut found = [false; 3];
        let mut known = false;
        for name in names.split([',', ' ']).filter(|n| !n.is_empty()) {
            let one = if !grouped && name.eq_ignore_ascii_case("title_and_code") {
                Some([true, true, false])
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
        if found[2] && found[0] != found[1] {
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
        let mut body = token;
        let mut closing = 0;
        if self.grouped {
            let tail = token.trim_end_matches(|c: char| !c.is_alphanumeric()).len();
            // The `)` of `f(x)` belongs to the `(` in the same word.
            let count = |sign| token[..tail].matches(sign).count();
            let mut own = count('(').saturating_sub(count(')'));
            for (i, c) in token[tail..].char_indices() {
                match c {
                    '(' => own += 1,
                    ')' if own > 0 => own -= 1,
                    ')' => {
                        if closing == 0 {
                            body = &token[..tail + i];
                        }
                        closing += 1;
                    }
                    _ => {}
                }
            }
        }
        // `-(AND)` excludes the word.
        let is_sign = body.len() == token.len() && !self.after_dash();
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
        if self.grouped && token.contains('"') {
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
    items: Vec<Item>,
}

/// A list in brackets, or the whole text.
struct List<'q> {
    fields: FieldMask,
    /// Its `(`, and whether an exclusion stands before it.
    open: &'q str,
    excluded: bool,
    runs: Vec<Run>,
    none: Vec<Item>,
    star: Option<&'q str>,
    /// The sign that waits for a word.
    waiting: Option<(Sign<'q>, &'q str)>,
    /// The field that waits for a word.
    field: Option<&'q str>,
    after_item: bool,
    after_excluded: bool,
    /// An exclusion that `AND` joins.
    and_not: Option<&'q str>,
    /// It holds nothing yet, not even a word without letters.
    empty: bool,
}

impl<'q> List<'q> {
    fn new(fields: FieldMask, open: &'q str, excluded: bool) -> Self {
        Self {
            fields,
            open,
            excluded,
            runs: vec![Run::default()],
            none: Vec::new(),
            star: None,
            waiting: None,
            field: None,
            after_item: false,
            after_excluded: false,
            and_not: None,
            empty: true,
        }
    }
}

/// Leaves out what is there a second time.
fn different<T: Clone + Eq + Hash>(list: &mut Vec<T>) {
    let mut seen = FxHashSet::default();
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
    let mut seen = FxHashSet::default();
    let mut words_at: Vec<(FieldMask, usize)> = Vec::new();
    for item in items {
        let kind = match item {
            Item::Words { fields, words, group } if !(all && group && words.len() > 1) => {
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
    first_note: Option<Note<'q>>,
    words: Vec<&'q str>,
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
        let list = self.list();
        let why = if !list.after_item {
            Some("it needs a word on both sides; in lower case it is a word")
        } else if or && list.after_excluded {
            Some(OR_EXCLUDED)
        } else {
            None
        };
        if or {
            list.runs.push(Run::default());
        } else if let Some(run) = list.runs.last_mut() {
            run.and = true;
        }
        (list.waiting, list.after_item) = (Some((sign, text)), false);
        if let Some(why) = why {
            self.note(text, why);
        }
    }

    fn not(&mut self, dash: bool, text: &'q str) {
        let list = self.list();
        let why = match list.waiting {
            Some((Sign::Not { dash: false }, _)) if !dash => Some("there are two in a row"),
            Some((Sign::Or, _)) => Some(OR_EXCLUDED),
            _ => None,
        };
        if matches!(list.waiting, Some((Sign::And, _))) {
            list.and_not = Some(text);
        }
        (list.waiting, list.after_item) = (Some((Sign::Not { dash }, text)), false);
        if let Some(why) = why {
            self.note(text, why);
        }
    }

    /// Whether what comes now is excluded, which ends the wait of the sign before it.
    fn begin(&mut self) -> bool {
        let list = self.list();
        let excluded = matches!(list.waiting.take(), Some((Sign::Not { .. }, _)));
        (list.field, list.empty) = (None, false);
        (list.after_item, list.after_excluded) = (true, excluded);
        excluded
    }

    fn put(&mut self, item: Item, excluded: bool) {
        let list = self.list();
        if excluded {
            list.none.push(item);
        } else if let Some(run) = list.runs.last_mut() {
            run.items.push(item);
        }
    }

    fn take(&mut self, piece: &Piece<'q>) {
        let Piece { sign, text } = *piece;
        match sign {
            Sign::And | Sign::Or => return self.join(sign, text),
            Sign::Not { dash } => return self.not(dash, text),
            Sign::Fields(fields) => {
                let list = self.list();
                (list.fields, list.empty) = (fields, false);
                if let Some(before) = list.field.replace(text) {
                    self.note(
                        before,
                        "there is nothing to search for in the field; add a word, or `*`",
                    );
                }
                return;
            }
            Sign::Open => {
                let excluded = self.begin();
                let fields = if excluded { FieldMask::All } else { self.list().fields };
                self.lists.push(List::new(fields, text, excluded));
                return;
            }
            Sign::Close => return self.close(),
            _ => {}
        }
        let excluded = self.begin();
        // Excluded parts are looked for in every field.
        let fields = if excluded { FieldMask::All } else { self.list().fields };
        let highlight = false;
        let item = match sign {
            Sign::Star => {
                if excluded {
                    self.note(text, "it has no word to exclude");
                } else {
                    self.list().star.get_or_insert(text);
                }
                return;
            }
            Sign::Words(token) => {
                if excluded && words(token).next().is_none() {
                    self.note(text, "it has no word to exclude");
                }
                if !excluded && !self.lists.iter().any(|l| l.excluded) {
                    self.words.extend(words(token));
                }
                let words: Vec<String> = words(token).map(as_typed).collect();
                if words.is_empty() {
                    return;
                }
                Item::Words { fields, words, group: false }
            }
            Sign::Phrase { inner, slop, open: [open_start, open_end] } => {
                // No word starts with a mark, but what is left of one after a cut can.
                let (first, rest) = if open_start {
                    let cut = &inner.trim_start()[1..];
                    cut.split_at(cut.find(|c| !in_word(c)).unwrap_or(cut.len()))
                } else {
                    ("", inner)
                };
                let first = Some(first).filter(|first| !first.is_empty());
                let mut terms: Vec<String> =
                    first.into_iter().chain(words(rest)).map(as_typed).collect();
                if terms.is_empty() {
                    return self.note(text, "it has no word to search for");
                }
                let tree = match (terms.len(), open_start, open_end) {
                    // A phrase of one word finds what the word finds, and is left out as one.
                    (1, false, false) if excluded => {
                        return self.put(Item::Words { fields, words: terms, group: false }, true);
                    }
                    (1, true, true) => {
                        return self.put(Item::Part { fields, needle: terms.remove(0) }, excluded);
                    }
                    (1, false, true) => {
                        QueryKind::Prefix { prefix: terms.remove(0), field_mask: fields, highlight }
                    }
                    _ => QueryKind::Phrase {
                        terms,
                        slop,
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
                let kind =
                    QueryKind::Prefix { prefix: as_typed(start), field_mask: fields, highlight };
                Item::Other { tree: (kind), required: false }
            }
            Sign::Typo { word, max_dist } => {
                let term = as_typed(word);
                let kind = QueryKind::Fuzzy { term, max_dist, field_mask: fields, highlight };
                Item::Other { tree: (kind), required: false }
            }
            _ => return,
        };
        self.put(item, excluded);
    }

    /// Notes what waits for a word at the end of a list.
    fn end(&mut self) {
        let list = self.list();
        let (waiting, field) = (list.waiting.take(), list.field.take());
        let or = list.runs.len() > 1;
        let (star, and_not) = (list.star, list.and_not.filter(|_| or));
        let alone = list.runs.iter().all(|r| r.items.is_empty());
        if let Some((_, text)) = waiting {
            self.note(text, "it needs a word after it; in lower case it is a word");
        }
        if let Some(text) = field {
            self.note(text, "there is nothing to search for in the field; add a word, or `*`");
        }
        if let Some(star) = star.filter(|_| !alone) {
            self.note(star, "`*` finds everything only alone or before excluded words");
        }
        if let Some(text) = and_not {
            let why = "it is left out of all results, also of those that OR adds; put what it belongs to in parentheses";
            self.note(text, why);
        }
    }

    fn close(&mut self) {
        self.end();
        let Some(list) = self.lists.pop() else { return };
        if list.empty {
            self.note(list.open, "there is nothing in the parentheses");
        }
        let excluded = list.excluded;
        // What is excluded as a list without `AND` is excluded one by one. One with an exclusion of its
        // own is excluded as a whole: `-(draft -final)` leaves out drafts that are not final. A second
        // sign alone changes nothing, as in `--draft`.
        let only_excludes = list.star.is_none() && list.runs.iter().all(|r| r.items.is_empty());
        let is_simple = list.none.is_empty() || only_excludes;
        if excluded && !list.runs.iter().any(|r| r.and) && is_simple {
            let items = list.runs.into_iter().flat_map(|r| r.items).chain(list.none);
            return self.list().none.extend(items);
        }
        let required = list.runs.iter().flat_map(|r| &r.items).any(Item::is_required);
        let Some(tree) = finish(list) else { return };
        let item = match tree {
            QueryKind::Terms { terms, require_all, field_mask, .. }
                if !require_all || terms.len() == 1 =>
            {
                Item::Words { fields: field_mask, words: terms, group: true }
            }
            QueryKind::Infix { needle, field_mask, .. } => {
                Item::Part { fields: field_mask, needle }
            }
            tree => Item::Other { tree, required },
        };
        self.put(item, excluded);
    }
}

/// What a list means, `None` when it has nothing to look for.
fn finish(mut list: List<'_>) -> Option<QueryKind> {
    let none = parts_of(list.none, false);
    let mut parts = Lists { none, ..Lists::default() };
    if list.runs.len() > 1 {
        let mut items = Vec::new();
        for run in list.runs {
            if run.and && run.items.len() > 1 {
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

pub(crate) fn read<'q>(text: &'q str, names: &dyn FieldNames) -> Read<'q> {
    if text.len() > MAX_QUERY_BYTES {
        return Read::refused(format!(
            "invalid search: its text has {} bytes; the most is {MAX_QUERY_BYTES}",
            text.len()
        ));
    }
    let mut lexer = Lexer {
        text,
        at: 0,
        names,
        pieces: Vec::new(),
        has_more: false,
        first_note: None,
        grouped: false,
    };
    let start_of = |at: usize| text.len() - text[at..].trim_start().len();
    lexer.at = start_of(0);
    if text[lexer.at..].starts_with('@') && lexer.fields(&text[lexer.at..]) {
        lexer.at = start_of(lexer.at);
    }
    let rest = &text[lexer.at..];
    let phrase_first = rest.starts_with('"') && lexer.phrase(rest);
    let brackets = brackets_of(&text[lexer.at..], phrase_first);
    lexer.grouped = brackets != Brackets::Marks;
    let (start, first) = (lexer.at, lexer.pieces.len());
    let note = lexer.first_note.take();
    lexer.run();
    let needs_pairs = matches!(brackets, Brackets::Paired | Brackets::Excluded);
    if needs_pairs && has_lone_bracket(&lexer.pieces) {
        lexer.pieces.truncate(first);
        (lexer.at, lexer.first_note, lexer.grouped) = (start, None, false);
        lexer.run();
    } else if brackets == Brackets::Excluded {
        keep_excluded(&mut lexer.pieces);
    }
    if lexer.has_more {
        return Read::refused(format!(
            "invalid search: its text has more than {MOST_PIECES} words and signs"
        ));
    }
    lexer.first_note = note.or(lexer.first_note);
    let Lexer { mut pieces, mut first_note, .. } = lexer;

    let is_field = |p: &Piece<'_>| matches!(p.sign, Sign::Fields(_));
    let no_words = pieces.iter().all(is_field);
    let is_too_deep = pair_brackets(&mut pieces, &mut first_note) > MOST_BRACKETS;
    let whole = List::new(FieldMask::All, text, false);
    let mut reader = Reader { lists: vec![whole], first_note, words: Vec::new() };
    if is_too_deep {
        return Read::without(too_deep(), None);
    }
    for piece in &pieces {
        reader.take(piece);
    }
    reader.end();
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
            keep(first_note, piece.text, || "the parenthesis has no partner");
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
            ("handbook -draf* -(memo AND form)", "(any: [handbook]; none: draf*, [memo & form])"),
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
                "@title (red OR \"blue mug\") AND @(title,code,body) tin",
                "(all: (any: [@title red], @title \"blue mug\"), [tin])",
            ),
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
            ("a* AND (b OR c -(d OR e*))", "(all: a*, (any: [b c]; none: [d], e*))"),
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
            "@(title,code,body) mug",
            "@title body (x)",
            "family -overtime",
            "-overtime",
            "policy NOT draft",
            "this and that or not",
            "@title mug",
            "@Title mug",
            "@title *",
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
            "note:mug -e-mail",
            "(paid leave",
            "handbook -(staff",
            "-(old draft policy",
            "overtime|(paid",
            "a|(paid|x",
            "@title red -(blue)) mug",
            "-(old) -(draft  or",
        ] {
            assert_eq!(check(query, &mapper), Ok(()), "{query}");
        }
    }

    #[test]
    fn a_sign_without_its_effect_is_refused_with_its_place() {
        let mapper = DocMapper::new(&IndexSchema::default());
        for (query, piece, at, why) in [
            ("@titel backpack", "titel", 2, "did you mean `@title`?"),
            ("@price mug", "price", 2, "are code, title, body"),
            ("@(title,cod) mug", "cod", 9, "did you mean `@code`?"),
            ("mug @(title,cod) red", "cod", 13, "did you mean `@code`?"),
            ("@(title mug", "@(title mug", 1, "no `)`"),
            ("@() mug", "@() mug", 1, "needs the name"),
            ("@title,code mug", "title,code", 2, "in parentheses"),
            ("@title, mug", "title,", 2, "in parentheses"),
            ("@(title, body) mug", "title, body", 3, "together, or in all"),
            ("@(Code,body) mug", "Code,body", 3, "together, or in all"),
            ("@title", "@title", 1, "nothing to search for"),
            ("mug @title", "@title", 5, "nothing to search for"),
            ("(red @title) mug*", "@title", 6, "nothing to search for"),
            ("red title:mug", "title:mug", 5, "start with `@title`"),
            ("CODE:123", "CODE:123", 1, "start with `@code`"),
            ("mug -title:draft", "title:draft", 6, "start with `@title`"),
            ("(title:draft) mug", "(title:draft)", 1, "start with `@title`"),
            ("mug -@title red", "@title", 6, "`-(@title draft)`"),
            ("\"backpack", "\"backpack", 1, "no partner"),
            ("für 5\" mug", "\"", 6, "no partner"),
            ("\"*foo* bar\"", "\"*foo* bar\"", 1, "in quotes, `*` works at the start"),
            ("@title \"foo * bar*\" -red", "\"foo * bar*\"", 8, "`\"*foo bar*\"`"),
            ("mug -\"old* draft\"", "\"old* draft\"", 6, "in quotes, `*` works"),
            ("\"**foo bar\"", "\"**foo bar\"", 1, "in quotes, `*` works"),
            ("\"foo bar *\"", "\"foo bar *\"", 1, "in quotes, `*` works"),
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
            ("a* OR b) c", ")", 8, "no partner"),
            ("a* AND ()", "(", 8, "nothing in the parentheses"),
            ("mug - blue", "-", 5, "right before it"),
            ("\"red mug\" -!", "!", 12, "no word to exclude"),
            ("backpack~3", "backpack~3", 1, "`word~1` or `word~2`"),
            ("backpack~", "backpack~", 1, "`word~1` or `word~2`"),
            ("a|-b", "-", 3, "put it at the end"),
            ("-a|b", "|", 3, "put it at the end"),
            ("a OR NOT b", "NOT", 6, "put it at the end"),
            ("a* OR b AND NOT c", "NOT", 13, "in parentheses"),
            ("e-mail~1", "e-mail~1", 1, "letters and digits only"),
            ("*e-ma*", "*e-ma*", 1, "letters and digits only"),
            ("*a*", "*a*", 1, "two letters or more"),
            ("*ab* *c*", "*c*", 6, "two letters or more"),
            ("*mug", "*mug", 1, "`*mug*`"),
            ("mug *", "*", 5, "before excluded words"),
            ("\"?\" mug", "\"?\"", 1, "no word to search for"),
            ("?!", "?!", 1, "no word"),
        ] {
            let error = check(query, &mapper).expect_err(query);
            let start = format!("invalid search: `{piece}` at character {at}: ");
            assert!(error.starts_with(&start) && error.contains(why), "{query}: {error}");
        }
    }

    #[test]
    fn fields_have_the_names_of_the_caller() {
        let schema = r#"{"fields":{"title":"name","code":["sku","maker"]}}"#;
        let mapper = DocMapper::new(&serde_json::from_str(schema).unwrap());
        for (query, tree) in [
            ("@name mug", "[@title mug]"),
            ("@sku mug", "[@code mug]"),
            ("@(name,maker) mug", "[@(title,code) mug]"),
            ("@title mug", "[@title mug]"),
            ("@Body mug", "[@body mug]"),
            ("mug AND @maker \"red tin\"", "(all: [mug], @code \"red tin\")"),
        ] {
            assert_eq!(check(query, &mapper), Ok(()), "{query}");
            assert_eq!(show(&read(query, &mapper).tree), tree, "{query}");
        }
        for (query, near) in [("@nme mug", "@name"), ("mug @(name,makr) red", "@maker")] {
            let error = check(query, &mapper).expect_err(query);
            assert!(error.ends_with(&format!("did you mean `{near}`?")), "{error}");
        }
        assert!(check("Name:mug", &mapper).unwrap_err().ends_with("start with `@name`"));
        assert!(check("@(name,body) mug", &mapper).is_err());
        assert!(check("@(sku,body) mug", &mapper).is_err());
    }

    /// Searches that need no group are the same requests as before there were groups. The rules here
    /// are those of that time, written once more.
    #[test]
    fn a_search_without_groups_has_a_kind_of_its_own() {
        const PIECES: [&str; 12] =
            ["a", "b-c", "-d", "-(e", "-(g)", "NOT", "AND", "OR", "|", "f(x)", "h)", "*hi*"];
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
            let words = signs(&["a", "b-c", "f(x)", "h)"]);
            // These have groups, or two kinds of parts.
            let left_out = text.find("-(e").is_some_and(|at| text[at..].contains(" h)"));
            if left_out
                || (and && or)
                || (part && (words || text.contains("NOT *")))
                || ((and || or) && signs(&["h)"]))
            {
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
            QueryKind::Terms { terms, field_mask: FieldMask::Title, .. } => {
                terms.iter().all(|t| t == "tin") && has("title tin")
            }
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
        let words = ["red", "mug", "blue", "tin", "red mug", "title tin"];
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
            ["handbook -(draft|memo)", "handbook -(draft | memo)", "handbook -(draft OR memo)"],
            ["a NOT (b|c)", "a NOT ( b |c )", "a -(b OR c)"],
            ["(a|b) c*", "( a | b ) c*", "(a OR b) c*"],
            ["a (b -(c))", "a ( b -( c ) )", "a b -c"],
            ["(a -(b c)) d", "( a NOT ( b c ) ) d", "a d -b -c"],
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

    /// What a person means by a text, for comparison with how it is read.
    #[derive(Clone, Debug)]
    enum Meant {
        /// One of `LEAVES`.
        Leaf(usize),
        Group(Box<Listed>),
    }

    /// Lists joined by `OR`, each with whether `AND` joins it, and what is excluded behind them.
    #[derive(Clone, Debug, Default)]
    struct Listed {
        runs: Vec<(bool, Vec<Meant>)>,
        none: Vec<Meant>,
    }

    /// How each is typed, by which of the words of `found` it finds documents, and whether it is required
    /// where neither `AND` nor `OR` joins it.
    const LEAVES: [(&str, usize, bool); 6] = [
        ("red", 0, false),
        ("mu*", 1, false),
        ("*lu*", 2, true),
        ("tin", 3, false),
        ("\"red mug\"", 4, true),
        ("(@title tin)", 5, false),
    ];

    impl Meant {
        fn is_required(&self) -> bool {
            match self {
                Self::Leaf(leaf) => LEAVES[*leaf].2,
                Self::Group(list) => list.is_required(),
            }
        }

        fn finds(&self, doc: usize) -> bool {
            match self {
                Self::Leaf(leaf) => doc >> LEAVES[*leaf].1 & 1 == 1,
                Self::Group(list) => list.finds(doc),
            }
        }

        /// Whether it leaves out a document when it is excluded.
        fn leaves_out(&self, doc: usize) -> bool {
            let Self::Group(list) = self else { return self.finds(doc) };
            let mut items = list.runs.iter().flat_map(|(_, items)| items);
            if list.runs.iter().all(|(_, items)| items.is_empty()) {
                // A second sign changes nothing.
                list.none.iter().any(|x| x.leaves_out(doc))
            } else if list.none.is_empty() && !list.runs.iter().any(|(and, _)| *and) {
                // Either of the others.
                items.any(|x| x.finds(doc))
            } else {
                list.finds(doc)
            }
        }

        fn text(&self, gap: &mut dyn FnMut() -> bool) -> String {
            match self {
                Self::Leaf(leaf) => LEAVES[*leaf].0.to_owned(),
                Self::Group(list) => {
                    let space = |yes: bool| if yes { " " } else { "" };
                    let (first, last) = (space(gap()), space(gap()));
                    format!("({first}{}{last})", list.text(gap))
                }
            }
        }
    }

    /// What an excluded part leaves out, one by one.
    fn excluded(x: &Meant, out: &mut Vec<Meant>) {
        match x {
            Meant::Group(list) if list.runs.iter().all(|(_, items)| items.is_empty()) => {
                list.none.iter().for_each(|x| excluded(x, out));
            }
            Meant::Group(list)
                if list.none.is_empty() && !list.runs.iter().any(|(and, _)| *and) =>
            {
                out.extend(list.runs.iter().flat_map(|(_, items)| items).cloned());
            }
            _ => out.push(x.clone()),
        }
    }

    impl Listed {
        fn is_required(&self) -> bool {
            self.runs.iter().flat_map(|(_, items)| items).any(Meant::is_required)
        }

        fn finds(&self, doc: usize) -> bool {
            if self.none.iter().any(|x| x.leaves_out(doc)) {
                return false;
            }
            let any = |items: &[Meant]| items.iter().any(|x| x.finds(doc));
            let all = |items: &[Meant]| items.iter().all(|x| x.finds(doc));
            match &self.runs[..] {
                [] => true,
                [(_, items)] if items.is_empty() => true,
                [(true, items)] => all(items),
                [(false, items)] if self.is_required() => {
                    items.iter().filter(|x| x.is_required()).all(|x| x.finds(doc))
                }
                runs => runs.iter().any(|(and, items)| if *and { all(items) } else { any(items) }),
            }
        }

        /// Each sign in one of the ways that it can be typed.
        fn text(&self, gap: &mut dyn FnMut() -> bool) -> String {
            let mut out = String::new();
            for (n, (and, items)) in self.runs.iter().enumerate() {
                if n > 0 {
                    let (sign, before, after) = (gap(), gap(), gap());
                    let space = |yes: bool| if yes { " " } else { "" };
                    let joined = [space(before), "|", space(after)].concat();
                    out += if sign { " OR " } else { &joined };
                }
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out += if *and { " AND " } else { " " };
                    }
                    out += &item.text(gap);
                }
            }
            for x in &self.none {
                // `AND NOT` makes the list one that `AND` joins, so it stands only behind such a list.
                if !out.is_empty() {
                    let is_all = matches!(&self.runs[..], [(true, _)]);
                    out += if is_all && gap() { " AND " } else { " " };
                }
                out = out + if gap() { "-" } else { "NOT " } + &x.text(gap);
            }
            out
        }

        /// In a search of only words, brackets are punctuation, but for those around what is excluded.
        fn of_only_words(self) -> Self {
            let mut plain = Self::default();
            let mut words = Vec::new();
            for item in self.runs.into_iter().flat_map(|(_, items)| items) {
                if let Meant::Group(list) = item {
                    let list = list.of_only_words();
                    words.extend(list.runs.into_iter().flat_map(|(_, items)| items));
                    plain.none.extend(list.none);
                } else {
                    words.push(item);
                }
            }
            for item in self.none {
                plain.none.push(match item {
                    Meant::Group(list) => Meant::Group(Box::new(list.of_only_words())),
                    leaf @ Meant::Leaf(_) => leaf,
                });
            }
            if !words.is_empty() {
                plain.runs.push((false, words));
            }
            plain
        }

        /// The same in a structured search.
        fn structured(&self) -> QueryKind {
            let of = |x: &Meant| match x {
                Meant::Leaf(leaf) => {
                    let (typed, ..) = LEAVES[*leaf];
                    read(typed, &BuiltIn).tree
                }
                Meant::Group(list) => list.structured(),
            };
            let mut left_out = Vec::new();
            self.none.iter().for_each(|x| excluded(x, &mut left_out));
            let mut lists = Lists { none: left_out.iter().map(of).collect(), ..Lists::default() };
            match &self.runs[..] {
                [(true, items)] => lists.all = items.iter().map(of).collect(),
                [(false, items)] if self.is_required() => {
                    let (required, others): (Vec<&Meant>, Vec<&Meant>) =
                        items.iter().partition(|x| x.is_required());
                    lists.all = required.into_iter().map(of).collect();
                    lists.prefer = others.into_iter().map(of).collect();
                }
                runs => {
                    for (and, items) in runs {
                        let items: Vec<QueryKind> = items.iter().map(of).collect();
                        if *and {
                            let all = Lists { all: items, ..Lists::default() };
                            lists.any.push(all.into_query(false));
                        } else {
                            lists.any.extend(items);
                        }
                    }
                }
            }
            lists.into_query(false)
        }
    }

    /// Lists of one to three with each sign between them and each behind them, and with one of `inside` in
    /// every place.
    fn lists_with(inside: &[Meant], leaf: &mut impl FnMut() -> Meant) -> Vec<Listed> {
        let mut out = Vec::new();
        for shape in 0..6 {
            for excluded in 0..3 {
                if shape == 0 && excluded == 0 {
                    continue;
                }
                let mut leaves = |n: usize| (0..n).map(|_| leaf()).collect::<Vec<_>>();
                let runs = match shape {
                    0 => vec![],
                    1 => vec![(false, leaves(1))],
                    2 => vec![(false, leaves(2))],
                    3 => vec![(true, leaves(2))],
                    4 => vec![(false, leaves(1)), (false, leaves(1))],
                    _ => vec![(true, leaves(2)), (false, leaves(1))],
                };
                let plain = Listed { runs, none: leaves(excluded) };
                let places = plain.runs.iter().map(|(_, items)| items.len()).sum::<usize>();
                for x in inside {
                    for place in 0..places + excluded {
                        let mut list = plain.clone();
                        let items = list.runs.iter_mut().flat_map(|(_, items)| items);
                        let at = items.chain(&mut list.none).nth(place);
                        *at.unwrap() = x.clone();
                        out.push(list);
                    }
                }
                out.push(plain);
            }
        }
        out
    }

    /// Every sign inside every other, two deep, as it is read and as a structured search, against what the
    /// guide says that it means.
    #[test]
    fn a_text_means_what_the_guide_says_however_its_signs_are_nested() {
        let mapper = DocMapper::new(&IndexSchema::default());
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut random = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 8) as usize % n
        };
        let mut leaf = {
            let mut random = random;
            move || Meant::Leaf(random(LEAVES.len()))
        };
        let groups = |lists: Vec<Listed>| -> Vec<Meant> {
            lists.into_iter().map(|list| Meant::Group(Box::new(list))).collect()
        };
        let inner = groups(lists_with(&[], &mut leaf));
        let middle = groups(lists_with(&inner, &mut leaf));
        let (mut compared, mut wrong) = (0, Vec::new());
        for list in lists_with(&middle, &mut leaf) {
            let text = list.text(&mut || random(2) == 0);
            let has_any = |signs: &[&str]| signs.iter().any(|sign| text.contains(sign));
            let list = if has_any(&["mu*", "@", " AND ", " OR ", "|"]) {
                list
            } else if !has_any(&["*", "\""]) {
                list.of_only_words()
            } else {
                // Only a phrase or `*parts*`, each with brackets of its own meaning.
                continue;
            };
            let want: Vec<usize> = (0..64).filter(|&doc| list.finds(doc)).collect();
            let query = list.structured();
            let has = |doc: usize| {
                move |word: &str| {
                    let words = ["red", "mug", "blue", "tin", "red mug", "title tin"];
                    words.iter().zip(0..).any(|(w, i)| *w == word && doc >> i & 1 == 1)
                }
            };
            let structured: Vec<usize> = (0..64).filter(|&doc| finds(&query, &has(doc))).collect();
            assert_eq!(structured, want, "{text} {query:?}");
            let _ = check(&text, &mapper);
            compared += 1;
            if found(&text) != want {
                wrong.push(text);
            }
        }
        wrong.sort_by_key(String::len);
        assert!(
            wrong.is_empty(),
            "{} of {compared}: {:#?}",
            wrong.len(),
            &wrong[..wrong.len().min(25)]
        );
        assert!(compared > 10_000, "{compared}");
    }
}

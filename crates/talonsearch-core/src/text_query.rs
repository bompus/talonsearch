//! Reads the text of a search into a tree.
//!
//! People type anything, so reading never fails: a sign that makes no sense is left out, and a note
//! says which one and why. `strict_syntax` refuses a text with a note.

use crate::analyzer::lowercase;
use crate::doc::{FieldMask, QueryKind};
use crate::mapping::closest;
use rustc_hash::FxHashSet;
use std::borrow::Cow;
use std::hash::Hash;

const OR_EXCLUDED: &str =
    "OR does not join an excluded word, which is left out of all results; put it at the end";
/// Trees deeper than this are cut. It is one more than a search can have, so a cut one is refused.
const CUT_DEPTH: usize = 9;
/// The same for brackets, of which most do nothing when there are so many.
const MOST_BRACKETS: usize = 32;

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

/// What a text means.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Tree {
    One(QueryKind),
    Many(Many),
}

/// What must match, what can, and what must not. `prefer` only raises a document.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Many {
    pub(crate) all: Vec<Tree>,
    pub(crate) any: Vec<Tree>,
    pub(crate) none: Vec<Tree>,
    pub(crate) prefer: Vec<Tree>,
}

/// A sign that was left out, or that is easily misread.
pub(crate) struct Note<'q> {
    pub(crate) piece: &'q str,
    #[cfg_attr(not(test), expect(dead_code, reason = "`strict_syntax` has its own words so far"))]
    pub(crate) why: Cow<'static, str>,
}

pub(crate) struct Read<'q> {
    pub(crate) tree: Tree,
    /// Words that no result has in any field.
    pub(crate) exclude_terms: Vec<String>,
    /// The first sign that was left out.
    pub(crate) note: Option<Note<'q>>,
    /// The plain words that are searched for, as they stand in the text.
    pub(crate) words: Vec<&'q str>,
    /// A search as `is_simple` says, or a single word with a sign.
    pub(crate) simple: bool,
    /// How many words and signs there are beside the field at the start.
    pub(crate) pieces: usize,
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

fn words_of(text: &str) -> impl DoubleEndedIterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty())
}

fn is_word(text: &str) -> bool {
    !text.is_empty() && text.chars().all(char::is_alphanumeric)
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

/// Whether `text` is a search as people have always typed it: words, or a phrase, or `*parts*`, and
/// excluded words. Brackets are punctuation there, as in `f(x)`, and so are quotes after a phrase.
fn is_simple(text: &str, phrase_first: bool) -> bool {
    if text.matches('"').count() % 2 == 1 {
        return false;
    }
    let (mut and, mut or, mut brackets, mut not) = (false, false, false, false);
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
            return false;
        }
        if excluded {
            if token.contains('*') {
                return false;
            }
        } else if phrase_first {
            return false;
        } else {
            for piece in token.split('|').filter(|t| !t.is_empty()) {
                match piece.strip_prefix('*').map(|t| t.strip_suffix('*')) {
                    Some(Some(_)) => parts = true,
                    Some(None) if piece == "*" => stars = true,
                    _ if piece.contains('*') => return false,
                    _ if piece.contains(char::is_alphanumeric) => words = true,
                    _ => signs = true,
                }
            }
        }
        brackets |= token.starts_with('(') || (token.ends_with(')') && !token.contains('('));
    }
    let mixed = and && or || words && stars || parts && (words || signs || stars);
    !(mixed || (and || or) && (brackets || phrase_first))
}

struct Lexer<'q, 'f> {
    text: &'q str,
    at: usize,
    names: &'f dyn FieldNames,
    pieces: Vec<Piece<'q>>,
    first_note: Option<Note<'q>>,
    /// Brackets, and quotes after the first phrase, are signs.
    grouped: bool,
    /// No `)` comes after this place, so nothing has to look for one again.
    last_close: usize,
}

impl<'q> Lexer<'q, '_> {
    fn note(&mut self, piece: &'q str, why: &'static str) {
        keep(&mut self.first_note, piece, || why);
    }

    fn push(&mut self, sign: Sign<'q>, len: usize) {
        self.pieces.push(Piece { sign, text: &self.text[self.at..self.at + len] });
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
        while let Some(c) = self.text[self.at..].chars().next() {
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
        self.push(Sign::Phrase { inner, slop }, len);
        true
    }

    /// Takes `@title` or `@(title,code)`, if there are such fields.
    fn fields(&mut self, rest: &'q str) -> bool {
        let grouped = rest.starts_with("@(");
        let (names, len) = if grouped {
            let close = if self.at < self.last_close { rest.find(')') } else { None };
            let Some(close) = close else {
                self.last_close = self.last_close.min(self.at);
                self.note(rest, "the list of fields has no `)`");
                return false;
            };
            (&rest[2..close], close + 1)
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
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
            if let Some(part) = part.filter(|p| p.len() >= 2 && is_word(p)) {
                return Sign::Part(part);
            }
            if let Some(start) = start.filter(|p| is_word(p)) {
                return Sign::Prefix(start);
            }
            let why = match part {
                Some(p) if p.len() == 1 => "a part of a word needs two letters or more",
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
        tree: Tree,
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

fn depth(tree: &Tree) -> usize {
    match tree {
        Tree::One(_) => 0,
        Tree::Many(m) => {
            let parts = m.all.iter().chain(&m.any).chain(&m.none).chain(&m.prefer);
            1 + parts.map(depth).max().unwrap_or(0)
        }
    }
}

/// The tree with these parts, which is a part itself when nothing else is in it.
fn combine(mut parts: Many) -> Tree {
    fn splice(list: &mut Vec<Tree>, inner: impl Fn(&mut Many) -> Option<Vec<Tree>>) {
        if list.iter().any(|t| matches!(t, Tree::Many(_))) {
            for mut tree in std::mem::take(list) {
                match &mut tree {
                    Tree::Many(m) => match inner(m) {
                        Some(parts) => list.extend(parts),
                        None => list.push(tree),
                    },
                    Tree::One(_) => list.push(tree),
                }
            }
        }
    }
    let alone = |m: &Many| m.none.is_empty() && m.prefer.is_empty();
    splice(&mut parts.all, |m| (alone(m) && m.any.is_empty()).then(|| std::mem::take(&mut m.all)));
    splice(&mut parts.any, |m| (alone(m) && m.all.is_empty()).then(|| std::mem::take(&mut m.any)));
    let one = alone(&parts) && parts.all.len() + parts.any.len() == 1;
    if let Some(tree) = one.then(|| parts.all.pop().or_else(|| parts.any.pop())).flatten() {
        return tree;
    }
    let mut lists = [&mut parts.all, &mut parts.any, &mut parts.none, &mut parts.prefer];
    let inner = lists.iter_mut().flat_map(|l| l.iter_mut());
    if let Some(deep) = inner.into_iter().find(|t| depth(t) >= CUT_DEPTH) {
        return std::mem::replace(deep, Tree::One(QueryKind::MatchAll));
    }
    Tree::Many(parts)
}

/// Leaves out what is there a second time.
fn different<T: Clone + Eq + Hash>(list: &mut Vec<T>) {
    let mut seen = FxHashSet::default();
    list.retain(|x| seen.insert(x.clone()));
}

/// The parts that a list has for `items`. Words of the same fields are one part.
fn parts_of(items: Vec<Item>, all: bool) -> Vec<Tree> {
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
            return vec![Tree::One(if needles.len() == 1 {
                QueryKind::Infix { needle: needles.remove(0), field_mask, highlight: false }
            } else {
                QueryKind::InfixTerms { needles, require_all: all, field_mask, highlight: false }
            })];
        }
    }
    let mut out: Vec<Tree> = Vec::new();
    let mut seen = FxHashSet::default();
    let mut words_at: Vec<(FieldMask, usize)> = Vec::new();
    for item in items {
        let kind = match item {
            Item::Words { fields, words, group } if !(all && group && words.len() > 1) => {
                if let Some(&(_, at)) = words_at.iter().find(|(f, _)| *f == fields) {
                    if let Tree::One(QueryKind::Terms { terms, .. }) = &mut out[at] {
                        terms.extend(words);
                    }
                    continue;
                }
                words_at.push((fields, out.len()));
                out.push(Tree::One(terms(fields, words, all)));
                continue;
            }
            Item::Words { fields, words, .. } => terms(fields, words, false),
            Item::Part { fields, needle } => {
                QueryKind::Infix { needle, field_mask: fields, highlight: false }
            }
            Item::Other { tree: Tree::One(kind), .. } => kind,
            Item::Other { tree, .. } => {
                out.push(tree);
                continue;
            }
        };
        if seen.insert(kind.clone()) {
            out.push(Tree::One(kind));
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
                if excluded && words_of(token).next().is_none() {
                    self.note(text, "it has no word to exclude");
                }
                if !excluded && !self.lists.iter().any(|l| l.excluded) {
                    self.words.extend(words_of(token));
                }
                let words: Vec<String> = words_of(token).map(lowercase).collect();
                if words.is_empty() {
                    return;
                }
                Item::Words { fields, words, group: false }
            }
            Sign::Phrase { inner, slop } => {
                let terms: Vec<String> = words_of(inner).map(lowercase).collect();
                if terms.is_empty() {
                    return self.note(text, "it has no word to search for");
                }
                // A phrase of one word finds what the word finds, and is left out as one.
                if excluded && terms.len() == 1 {
                    Item::Words { fields, words: terms, group: false }
                } else {
                    let kind = QueryKind::Phrase { terms, slop, field_mask: fields, highlight };
                    Item::Other { tree: Tree::One(kind), required: true }
                }
            }
            Sign::Part(needle) => Item::Part { fields, needle: lowercase(needle) },
            Sign::Prefix(start) => {
                let kind =
                    QueryKind::Prefix { prefix: lowercase(start), field_mask: fields, highlight };
                Item::Other { tree: Tree::One(kind), required: false }
            }
            Sign::Typo { word, max_dist } => {
                let term = lowercase(word);
                let kind = QueryKind::Fuzzy { term, max_dist, field_mask: fields, highlight };
                Item::Other { tree: Tree::One(kind), required: false }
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
        let joined = list.runs.len() > 1;
        // What is excluded as a list without `AND` is excluded one by one. A second `-` in it
        // changes nothing, as in `--draft`.
        if excluded && !list.runs.iter().any(|r| r.and) && (list.none.is_empty() || !joined) {
            let items = list.runs.into_iter().flat_map(|r| r.items).chain(list.none);
            return self.list().none.extend(items);
        }
        let required = list.runs.iter().flat_map(|r| &r.items).any(Item::is_required);
        let Some(tree) = finish(list) else { return };
        let item = match tree {
            Tree::One(QueryKind::Terms { terms, require_all, field_mask, .. })
                if !require_all || terms.len() == 1 =>
            {
                Item::Words { fields: field_mask, words: terms, group: true }
            }
            Tree::One(QueryKind::Infix { needle, field_mask, .. }) => {
                Item::Part { fields: field_mask, needle }
            }
            tree => Item::Other { tree, required },
        };
        self.put(item, excluded);
    }
}

/// What a list means, `None` when it has nothing to look for.
fn finish(mut list: List<'_>) -> Option<Tree> {
    let none = parts_of(list.none, false);
    let mut parts = Many { none, ..Many::default() };
    if list.runs.len() > 1 {
        let mut items = Vec::new();
        for run in list.runs {
            if run.and && run.items.len() > 1 {
                let required = run.items.iter().any(Item::is_required);
                let all = parts_of(run.items, true);
                let tree = combine(Many { all, ..Many::default() });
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
        return list.star.map(|_| Tree::One(QueryKind::MatchAll));
    }
    Some(combine(parts))
}

pub(crate) fn read<'q>(text: &'q str, names: &dyn FieldNames) -> Read<'q> {
    let mut lexer = Lexer {
        text,
        at: 0,
        names,
        pieces: Vec::new(),
        first_note: None,
        grouped: false,
        last_close: text.len(),
    };
    let start_of = |at: usize| text.len() - text[at..].trim_start().len();
    lexer.at = start_of(0);
    if text[lexer.at..].starts_with('@') && lexer.fields(&text[lexer.at..]) {
        lexer.at = start_of(lexer.at);
    }
    let rest = &text[lexer.at..];
    let phrase_first = rest.starts_with('"') && lexer.phrase(rest);
    lexer.grouped = !is_simple(&text[lexer.at..], phrase_first);
    lexer.run();
    let Lexer { mut pieces, mut first_note, grouped, .. } = lexer;

    let is_field = |p: &Piece<'_>| matches!(p.sign, Sign::Fields(_));
    let no_words = pieces.iter().all(is_field);
    let count = pieces.iter().filter(|p| !is_field(p)).count();
    let simple = !grouped || count == 1;
    let too_deep = pair_brackets(&mut pieces, &mut first_note) > MOST_BRACKETS;
    let whole = List::new(FieldMask::All, text, false);
    let mut reader = Reader { lists: vec![whole], first_note, words: Vec::new() };
    if too_deep {
        let all = Tree::One(QueryKind::MatchAll);
        let tree = (0..CUT_DEPTH)
            .fold(all, |inner, _| Tree::Many(Many { all: vec![inner], ..Many::default() }));
        return Read {
            tree,
            exclude_terms: Vec::new(),
            note: None,
            words: Vec::new(),
            simple,
            pieces: count,
        };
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
            return Tree::One(QueryKind::MatchAll);
        }
        reader.note(text.trim(), "it has no word to search for");
        let (terms, require_all) = (Vec::new(), false);
        Tree::One(QueryKind::Terms { terms, require_all, field_mask, highlight: false })
    });
    let Reader { first_note: note, words, .. } = reader;
    Read { tree, exclude_terms, note, words, simple, pieces: count }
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
    use std::time::{Duration, Instant};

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
            let text = format!("{start}{}{end}", piece.repeat(1_000_000 / piece.len()));
            let started = Instant::now();
            read(&text, &BuiltIn);
            let took = started.elapsed();
            assert!(took < Duration::from_secs(5), "{piece:?}: {took:?}");
        }
        for (open, close) in [("(", ")"), ("(a* OR ", ")"), ("-(a* AND ", " b*)")] {
            let text = format!("x* {}y*{}", open.repeat(100_000), close.repeat(100_000));
            let started = Instant::now();
            let read = read(&text, &BuiltIn);
            assert!(started.elapsed() < Duration::from_secs(5), "{open:?}");
            assert!(depth(&read.tree) >= CUT_DEPTH, "{open:?}");
        }
    }
}

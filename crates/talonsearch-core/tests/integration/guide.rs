//! What a typed search finds, against what `docs/searching.md` says that it finds. The reading here is
//! written from the sentences of the guide, which stand beside each rule, and not from the engine.

use std::collections::BTreeSet;
use talonsearch_core::{DocInput, IndexSchema, ParsedSearchRequest, StemmerMode, TalonEngine};

/// Title, code and body.
type Fields = [bool; 3];
const EVERY: Fields = [true; 3];

#[derive(Debug, Clone)]
enum Part {
    Word(String, Fields),
    Phrase { words: Vec<String>, between: usize, cut: [bool; 2], fields: Fields },
    Start(String, Fields),
    Inside(String, Fields),
    Typo(String, usize, Fields),
    Everything,
    Group(List),
}

/// What stands in parentheses, or the whole text: lists with an `OR` between them, and what is excluded.
#[derive(Debug, Clone, Default)]
struct List {
    /// Each with whether an `AND` stands in it.
    sides: Vec<(bool, Vec<Part>)>,
    none: Vec<Part>,
}

/// Why the guide gives a text no meaning. A search with `strict_syntax` has to refuse it.
type Refused = &'static str;

/// Title, code and body as words.
struct Doc([Vec<String>; 3]);

impl Part {
    /// "With neither of them, phrases and parts of words must be there. [...] A group in parentheses is
    /// like a phrase if it has one, and like a word if not."
    fn must_be_there(&self) -> bool {
        match self {
            Self::Phrase { .. } | Self::Inside(..) => true,
            Self::Group(list) => list.sides.iter().flat_map(|s| &s.1).any(Self::must_be_there),
            _ => false,
        }
    }

    fn is_everything(&self) -> bool {
        match self {
            Self::Everything => true,
            Self::Group(list) => {
                let mut parts = list.sides.iter().flat_map(|side| &side.1);
                list.none.is_empty() && parts.all(Self::is_everything)
            }
            _ => false,
        }
    }

    /// Whether it only leaves out.
    fn only_excludes(&self) -> bool {
        match self {
            Self::Group(list) => {
                let mut parts = list.sides.iter().flat_map(|side| &side.1);
                !self.is_everything() && parts.all(|p| p.is_everything() || p.only_excludes())
            }
            _ => false,
        }
    }

    fn finds(&self, doc: &Doc) -> bool {
        let any = |fields: &Fields, fits: &dyn Fn(&str) -> bool| {
            let searched = doc.0.iter().zip(fields).filter(|(_, searched)| **searched);
            searched.flat_map(|(words, _)| words).any(|word| fits(word))
        };
        match self {
            Self::Word(word, fields) => any(fields, &|w| w == word),
            // "every word that starts with this"
            Self::Start(start, fields) => any(fields, &|w| w.starts_with(start.as_str())),
            // "every word with this part"
            Self::Inside(part, fields) => any(fields, &|w| w.contains(part.as_str())),
            // "the word with one typo, or with two"
            Self::Typo(word, most, fields) => any(fields, &|w| typos(w, word) <= *most),
            // "everything, to filter, sort or count"
            Self::Everything => true,
            Self::Group(list) => list.finds(doc),
            // "the words next to each other, in this order", "the same with up to 3 words in between",
            // "the first word can be cut at its start, the last at its end"
            Self::Phrase { words, between, cut, fields } => {
                let last = words.len() - 1;
                let fits = |n: usize, w: &str| match (cut[0] && n == 0, cut[1] && n == last) {
                    (true, true) => w.contains(&words[n]),
                    (true, false) => w.ends_with(&words[n]),
                    (false, true) => w.starts_with(&words[n]),
                    (false, false) => w == words[n],
                };
                let in_field = |text: &Vec<String>| {
                    (0..text.len()).filter(|&at| fits(0, &text[at])).any(|first| {
                        let mut at = Some(first);
                        for n in 1..words.len() {
                            let from = at.map_or(text.len(), |at| at + 1);
                            at = (from..text.len()).find(|&i| fits(n, &text[i]));
                        }
                        at.is_some_and(|at| at <= first + last + between)
                    })
                };
                doc.0.iter().zip(fields).any(|(text, searched)| *searched && in_field(text))
            }
        }
    }
}

impl List {
    fn is_empty(&self) -> bool {
        self.none.is_empty() && self.sides.iter().all(|side| side.1.is_empty())
    }

    fn finds(&self, doc: &Doc) -> bool {
        // "What is excluded is left out of the whole list it stands in."
        if self.none.iter().any(|part| part.finds(doc)) {
            return false;
        }
        let is_or = self.sides.len() > 1;
        self.sides.iter().any(|(and, parts)| {
            let mut must = parts.iter().filter(|part| part.must_be_there()).peekable();
            match () {
                // "`-` and `NOT` leave out": only documents without it are asked for.
                () if parts.is_empty() => true,
                // "A space means `AND` beside an `AND`, and `OR` beside an `OR`."
                () if *and => parts.iter().all(|part| part.finds(doc)),
                () if is_or => parts.iter().any(|part| part.finds(doc)),
                // "phrases and parts of words must be there. Words, `start*` and `typo~1` need not be [...];
                // without a phrase or a part beside them, one is enough."
                () if must.peek().is_some() => must.all(|part| part.finds(doc)),
                () => parts.iter().any(|part| part.finds(doc)),
            }
        })
    }
}

/// How many letters are wrong, missing, too many or swapped with the next.
fn typos(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut d = vec![vec![0; b.len() + 1]; a.len() + 1];
    for i in 0..=a.len() {
        for j in 0..=b.len() {
            d[i][j] = if i == 0 || j == 0 {
                i + j
            } else {
                let wrong = usize::from(a[i - 1] != b[j - 1]);
                let mut least = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + wrong);
                if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                    least = least.min(d[i - 2][j - 2] + 1);
                }
                least
            };
        }
    }
    d[a.len()][b.len()]
}

const SIGNS: [&str; 3] = ["AND", "OR", "NOT"];

struct Reader<'t> {
    text: &'t [char],
    at: usize,
}

/// The field that holds, and whether a word has been looked for in it.
struct Field {
    fields: Fields,
    typed: bool,
    used: bool,
}

impl Reader<'_> {
    fn next(&self) -> Option<char> {
        self.text.get(self.at).copied()
    }

    fn skip_spaces(&mut self) {
        while self.next().is_some_and(char::is_whitespace) {
            self.at += 1;
        }
    }

    /// What is typed from here to a space or `|`.
    fn typed(&self) -> String {
        self.text[self.at..].iter().take_while(|c| !c.is_whitespace() && **c != '|').collect()
    }

    fn is_at_end_of_word(&self) -> bool {
        self.next().is_none_or(|c| c.is_whitespace() || c == '|' || c == ')')
    }

    /// The `)` of a group: "They open at the start of a word and close at its end". Punctuation can follow
    /// it, but not "a sign right behind a phrase or a parenthesis".
    fn close(&mut self) -> Result<(), Refused> {
        self.at += 1;
        while self.next().is_some_and(|c| ",.;:!?".contains(c)) {
            self.at += 1;
        }
        self.is_at_end_of_word().then_some(()).ok_or("something right behind a parenthesis")
    }

    /// `outer` is the field that holds before it, which one of its own takes the place of.
    fn list(&mut self, outer: &mut Field, is_inside: bool) -> Result<List, Refused> {
        let mut own: Option<Field> = None;
        let mut list = List::default();
        let mut side: (bool, Vec<Part>) = Default::default();
        // The sign that has no word yet, and what stands before it.
        let mut join: Option<&str> = None;
        let mut left: Option<&str> = None;
        let (mut has_and, mut star, mut has_words) = (false, false, false);
        loop {
            self.skip_spaces();
            let word = self.typed();
            match self.next() {
                None if is_inside => return Err("a parenthesis without a partner"),
                None => break,
                Some(')') if is_inside => {
                    self.close()?;
                    break;
                }
                Some(')') => return Err("a parenthesis without a partner"),
                _ => {}
            }
            // "Only `AND`, `OR` and `NOT` in capitals are signs."
            let sign = SIGNS.into_iter().find(|sign| word.trim_end_matches(')') == *sign);
            let field = own.as_mut().unwrap_or(outer);
            if sign == Some("OR") || self.next() == Some('|') {
                self.at += if sign.is_some() { 2 } else { 1 };
                match left.take() {
                    None => return Err("`OR` without a word"),
                    Some("excluded") => return Err("an excluded word [...] before `OR`"),
                    _ => {}
                }
                list.sides.push(std::mem::take(&mut side));
                join = Some("OR");
                continue;
            }
            if sign == Some("AND") {
                self.at += 3;
                left.take().ok_or("`AND` without a word")?;
                (side.0, has_and, join) = (true, true, Some("AND"));
                continue;
            }
            // Alone it is punctuation that looks like a sign.
            if word == "-" {
                return Err("`-` without a word");
            }
            if sign == Some("NOT") || self.next() == Some('-') {
                self.at += if sign.is_some() { 3 } else { 1 };
                if join.take() == Some("OR") {
                    return Err("an excluded word right after `OR`");
                }
                if field.typed && !field.used {
                    return Err("`@title -draft`");
                }
                if sign.is_some() {
                    self.skip_spaces();
                }
                let is_word = sign.is_none();
                list.none.extend(self.excluded(is_word)?);
                left = Some("excluded");
                continue;
            }
            if self.next() == Some('@') {
                if own.as_ref().is_some_and(|field| !field.used) {
                    return Err("fields that [...] have no word of their own");
                }
                own = Some(Field { fields: self.fields()?, typed: true, used: false });
                continue;
            }
            let parts = if self.next() == Some('(') {
                self.at += 1;
                // "`@field` holds until the next `@field` or the closing parenthesis."
                vec![Part::Group(self.list(field, true)?)]
            } else {
                let parts = self.parts(field.fields)?;
                field.used |= !parts.is_empty() && !parts[0].is_everything();
                parts
            };
            if parts.is_empty() {
                // "Punctuation" is no word, and no sign either.
                continue;
            }
            if parts[0].is_everything() {
                if star {
                    return Err("a second `*`");
                }
                star = true;
            } else {
                has_words = true;
                (join, left) = (None, Some("word"));
            }
            side.1.extend(parts);
        }
        if join.is_some() {
            return Err("`AND`, `OR` or `|` without a word");
        }
        if own.is_some_and(|field| !field.used) {
            return Err("fields that [...] have no word of their own");
        }
        // "Documents with [a word] come higher", which a group that only leaves out has not.
        let is_weak = list.sides.is_empty() && !side.0 && side.1.iter().any(Part::must_be_there);
        if is_weak && side.1.iter().any(Part::only_excludes) {
            return Err("a group of only exclusions beside a phrase");
        }
        if star && has_words {
            return Err("`*` beside words");
        }
        if has_and && !list.sides.is_empty() && !list.none.is_empty() {
            return Err("one in a list with both `AND` and `OR`");
        }
        if is_inside && !star && !has_words && list.none.is_empty() {
            return Err("parentheses without [...] a word in them");
        }
        list.sides.push(side);
        Ok(list)
    }

    /// "`-` and `NOT` leave out one thing, a word, phrase or pattern, in every field. In parentheses they
    /// leave out each of several [...]. `-(@title draft memo)` looks only in the title. No other sign works
    /// in these parentheses."
    fn excluded(&mut self, is_word: bool) -> Result<Vec<Part>, Refused> {
        if self.next() != Some('(') {
            // Right behind `-`, `AND` is a word.
            let capitals = SIGNS.contains(&self.typed().trim_end_matches(')'));
            if capitals && !is_word || self.next() == Some('-') {
                return Err("`NOT` or `-` without a word");
            }
            if self.next() == Some('@') {
                return Err(
                    "a sign that does nothing: an excluded word is left out of every field",
                );
            }
            let parts = self.parts(EVERY)?;
            return match &parts[..] {
                [] | [Part::Everything] => Err("`NOT` or `-` without a word"),
                _ => Ok(parts),
            };
        }
        self.at += 1;
        let (mut fields, mut parts, mut first) = (EVERY, Vec::new(), true);
        loop {
            self.skip_spaces();
            match self.next() {
                None => return Err("a parenthesis without a partner"),
                Some(')') => break,
                Some('@') if first => fields = self.fields()?,
                Some('(' | '|' | '-' | '@') => return Err("signs in excluded parentheses"),
                _ if SIGNS.contains(&self.typed().trim_end_matches(')')) => {
                    return Err("signs in excluded parentheses");
                }
                _ => match self.parts(fields)? {
                    one if matches!(one[..], [Part::Everything]) => return Err("`*` beside words"),
                    more => parts.extend(more),
                },
            }
            first = false;
        }
        self.close()?;
        if parts.is_empty() {
            return Err("parentheses without [...] a word in them");
        }
        Ok(parts)
    }

    /// `@title` or `@(title,code)`.
    fn fields(&mut self) -> Result<Fields, Refused> {
        self.at += 1;
        let in_list = self.next() == Some('(');
        let mut name = String::new();
        if in_list {
            self.at += 1;
            while let Some(c) = self.next().filter(|c| *c != ')') {
                name.push(c);
                self.at += 1;
            }
            self.next().ok_or("fields that do not exist")?;
            self.at += 1;
        } else {
            while !self.is_at_end_of_word() {
                name.push(self.text[self.at]);
                self.at += 1;
            }
        }
        let mut fields = [false; 3];
        if in_list && name.split(',').any(|name| name.trim().is_empty()) {
            return Err("a comma without a field");
        }
        for name in name.split([',', ' ']).filter(|name| !in_list || !name.is_empty()) {
            let at = ["title", "code", "body"].iter().position(|f| *f == name);
            fields[at.ok_or("fields that do not exist")?] = true;
        }
        match fields {
            // "`@(title,code,body)` goes back to all fields."
            [true, false, true] | [false, true, true] => Err("two fields that no search has"),
            _ => Ok(fields),
        }
    }

    /// One part, or the words of one that punctuation splits.
    fn parts(&mut self, fields: Fields) -> Result<Vec<Part>, Refused> {
        if self.next() == Some('"') {
            return self.phrase(fields).map(|part| vec![part]);
        }
        // "`f(x)` is two words": its parentheses are a part of it.
        let (mut word, mut open) = (String::new(), 0);
        while let Some(c) = self.next().filter(|c| !c.is_whitespace() && *c != '|') {
            open += i32::from(c == '(') - i32::from(c == ')');
            if open < 0 {
                open = 0;
                break;
            }
            word.push(c);
            self.at += 1;
        }
        if open > 0 {
            return Err("a parenthesis without a partner");
        }
        pattern(&plain(&word), fields)
    }

    fn phrase(&mut self, fields: Fields) -> Result<Part, Refused> {
        self.at += 1;
        let mut inner = String::new();
        while let Some(c) = self.next().filter(|c| *c != '"') {
            inner.push(c);
            self.at += 1;
        }
        self.next().ok_or("quotes without a partner")?;
        self.at += 1;
        let mut between = 0;
        // "`\"family leave\"~3`", also with a space before it
        let spaces = self.text[self.at..].iter().take_while(|c| c.is_whitespace()).count();
        let behind = &self.text[self.at + spaces..];
        if behind.first() == Some(&'~') && behind.get(1).is_some_and(char::is_ascii_digit) {
            self.at += spaces + 1;
            let mut number = String::new();
            while let Some(c) = self.next().filter(char::is_ascii_digit) {
                number.push(c);
                self.at += 1;
            }
            between = number.parse().map_err(|_| "a `~` without a number")?;
            if between > 32 {
                return Err("32 at most");
            }
        }
        if self.next().is_some_and(|c| c.is_alphanumeric() || "\"*~@(-".contains(c)) {
            return Err("something right behind a phrase");
        }
        let inner = plain(inner.trim());
        let from = inner.strip_prefix('*').filter(|w| w.starts_with(char::is_alphanumeric));
        let left = from.unwrap_or(&inner);
        let to = left.strip_suffix('*').filter(|w| w.ends_with(char::is_alphanumeric));
        let cut = [from.is_some(), to.is_some()];
        let left = to.unwrap_or(left);
        if left.contains('*') {
            return Err(
                "`*` in quotes anywhere but at the start of the first word or the end of the last",
            );
        }
        // "`atendance~1`, `atendance~2`, `~atendance`"
        let is_typo = |word: &str| {
            let (word, most) = word.split_once('~').unwrap_or_default();
            let word = word.trim_start_matches(|c: char| !c.is_alphanumeric());
            // "`10~20` is a range".
            let is_number = word.chars().all(|c| c.is_ascii_digit());
            !is_number && word.chars().all(char::is_alphanumeric) && matches!(most, "1" | "2")
        };
        if left.split_whitespace().any(is_typo) {
            return Err("a typo in quotes");
        }
        let words: Vec<String> = words_of(left);
        if words.is_empty() {
            return Err("quotes with no word");
        }
        if words.len() == 1 && between > 0 {
            return Err("`\"mug\"~3`");
        }
        if cut == [true, true] && words.len() == 1 && words[0].len() < 2 {
            return Err("`*a*`");
        }
        // "One word, `\"*foo*\"`, is the same as `*foo*`."
        Ok(match (&words[..], cut) {
            ([word], [true, true]) => Part::Inside(word.clone(), fields),
            _ => Part::Phrase { words, between, cut, fields },
        })
    }
}

/// "A word is the same with and without accents".
fn plain(text: &str) -> String {
    text.to_lowercase().replace('ü', "u").replace('è', "e")
}

/// "Punctuation inside a word splits it."
fn words_of(text: &str) -> Vec<String> {
    let words = text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty());
    words.map(str::to_owned).collect()
}

/// A word that can have the signs of a pattern.
fn pattern(word: &str, fields: Fields) -> Result<Vec<Part>, Refused> {
    let is_word = |w: &str| !w.is_empty() && w.chars().all(char::is_alphanumeric);
    if word == "*" {
        return Ok(vec![Part::Everything]);
    }
    if let Some(start) = word.strip_suffix('*').filter(|w| is_word(w)) {
        return Ok(vec![Part::Start(start.to_owned(), fields)]);
    }
    let part = word.strip_prefix('*').and_then(|w| w.strip_suffix('*')).filter(|w| is_word(w));
    if let Some(part) = part {
        // "every word with this part, of two letters or more"
        return if part.len() < 2 {
            Err("`*a*`")
        } else {
            Ok(vec![Part::Inside(part.to_owned(), fields)])
        };
    }
    if let Some((typed, most)) = word.split_once('~') {
        let (typed, most) = if typed.is_empty() { (most, "1") } else { (typed, most) };
        return match most {
            "1" | "2" if is_word(typed) => {
                Ok(vec![Part::Typo(typed.to_owned(), most.parse().unwrap(), fields)])
            }
            _ => Err("`word~3`"),
        };
    }
    if word.contains('*') {
        return Err("`*mug`");
    }
    if word.contains('"') {
        return Err("quotes without a partner");
    }
    if word.starts_with('@') {
        return Err("fields that do not exist");
    }
    if ["title:", "code:", "body:"].iter().any(|field| word.starts_with(field)) {
        return Err("`title:mug`");
    }
    Ok(words_of(word).into_iter().map(|word| Part::Word(word, fields)).collect())
}

/// What the guide says that a text means.
fn meaning(text: &str) -> Result<List, Refused> {
    let text: Vec<char> = text.chars().collect();
    let mut every = Field { fields: EVERY, typed: false, used: false };
    let list = Reader { text: &text, at: 0 }.list(&mut every, false)?;
    if list.is_empty() && !text.iter().all(|c| c.is_whitespace()) {
        return Err("a text of only punctuation");
    }
    Ok(list)
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 8) as usize % n
    }

    fn one<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len())]
    }

    fn part(&mut self) -> &'static str {
        self.one(&[
            "red",
            "mug",
            "blue",
            "tin",
            "red-mug",
            "BLUE",
            "rèd",
            "blüe",
            "f(tin)",
            "?",
            "re*",
            "mu*",
            "*lu*",
            "*in*",
            "*ed*",
            "mgu~1",
            "bleu~2",
            "~tim",
            "\"red mug\"",
            "\"mug tin\"~2",
            "\"*ed mu*\"",
            "\"blue\"",
            "\"tin bl*\"",
            "\"10~20 mug\"",
            "\"red mug\", tin",
            "*",
        ])
    }

    /// A list with parts of every kind, joined in every way, one in another up to `deep` times.
    fn list(&mut self, deep: usize) -> String {
        let join = self.one(&[" ", " ", " AND ", " OR ", "|", " | ", "mixed"]);
        let mut out = String::new();
        if self.below(6) == 0 {
            out += self.one(&["@title ", "@(title,code,body) ", "@(title, code) "]);
        }
        for i in 0..=self.below(3) {
            if i > 0 {
                out += if join == "mixed" { self.one(&[" ", " AND ", " OR "]) } else { join };
            }
            if self.below(8) == 0 {
                out += self.one(&["@title ", "@body ", "@(title,code) ", "@code "]);
            }
            out += &self.item(deep);
        }
        for _ in 0..self.below(3).saturating_sub(usize::from(deep > 1)) {
            out += self.one(&[" -", " NOT ", " AND NOT ", " -"]);
            if self.below(2) == 0 {
                out += self.part();
                continue;
            }
            let (space, field) = (self.one(&["", "", " "]), self.one(&["", "", "@title "]));
            let parts: Vec<_> = (0..=self.below(3)).map(|_| self.part()).collect();
            out += &["(", space, field, &parts.join(" "), space, ")"].concat();
        }
        out
    }

    fn item(&mut self, deep: usize) -> String {
        if deep > 0 && self.below(3) == 0 {
            let space = self.one(&["", "", " "]);
            return format!("({space}{}{space})", self.list(deep - 1));
        }
        if self.below(20) == 0 {
            return self.one(&["(-blue)", "(* -mu*)", "((-tin))"]).to_owned();
        }
        self.part().to_owned()
    }

    /// Signs where nobody puts them.
    fn spoil(&mut self, text: &str) -> String {
        let mut chars: Vec<char> = text.chars().collect();
        for _ in 0..=self.below(2) {
            let at = self.below(chars.len() + 1);
            let sign = self.one(&[
                "\"",
                "*",
                "~",
                "@",
                "(",
                ")",
                "-",
                "|",
                " ",
                "@title ",
                " NOT ",
                " AND ",
                " OR ",
                ",",
                "~1",
                ":",
                "NOT @body ",
                "-@title ",
                " (?) ",
                " ? ",
                "a\"b\"c",
                " ( ",
                " ) ",
                "@body -",
                "-(",
            ]);
            if self.below(4) == 0 && at < chars.len() {
                chars.remove(at);
            } else {
                chars.splice(at..at, sign.chars());
            }
        }
        chars.into_iter().collect()
    }
}

fn found(engine: &TalonEngine, query: &str, strict_syntax: bool) -> Result<BTreeSet<u64>, String> {
    let asked = ParsedSearchRequest {
        query: query.to_owned(),
        strict_syntax,
        limit: 1_000,
        ..ParsedSearchRequest::default()
    };
    let req = asked.into_search_request(engine.mapper())?;
    Ok(engine.search(&req).unwrap().hits.iter().map(|hit| hit.id).collect())
}

fn index(name: &str) -> (std::path::PathBuf, TalonEngine, Vec<Doc>) {
    let dir = std::env::temp_dir().join(format!("talon_guide_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let schema = IndexSchema { language: StemmerMode::None, ..IndexSchema::default() };
    let engine = TalonEngine::create_empty(&dir, schema).unwrap();
    let random = &mut Random(7);
    let mut text = |most: usize| -> Vec<String> {
        (0..random.below(most + 1))
            .map(|_| random.one(&["red", "mug", "blue", "tin"]).to_owned())
            .collect()
    };
    let docs: Vec<Doc> = (0..300).map(|_| Doc([text(2), text(1), text(4)])).collect();
    let stored = docs.iter().zip(1..).map(|(doc, id)| {
        let [title, code, body] = doc.0.each_ref().map(|words| words.join(" "));
        DocInput { id, title, code, body, ..DocInput::default() }
    });
    engine.upsert(stored.collect()).unwrap();
    engine.flush_l0(1).unwrap();
    (dir, engine, docs)
}

fn rounds(count: usize) -> usize {
    count * std::env::var("MORE").map_or(1, |m| m.parse().unwrap())
}

/// `strict_syntax` takes a text only if the guide gives it a meaning, and then finds what that is. Without
/// it, the same is found.
#[test]
fn what_strict_syntax_takes_means_what_the_guide_says() {
    let (dir, engine, docs) = index("means");
    let random = &mut Random(std::env::var("SEED").map_or(1, |s| s.parse().unwrap()));
    let (mut compared, mut refused, mut wrong) = (0, 0, Vec::new());
    for n in 0..rounds(12_000) {
        let mut text = random.list(2);
        if n % 2 == 0 {
            text = random.spoil(&text);
        }
        let got = match found(&engine, &text, true) {
            Ok(got) => got,
            Err(why) => {
                refused += 1;
                // Only as it stood before anything was put into it, and unless it is too large.
                if n % 2 == 1 && !why.contains("the most is") && meaning(&text).is_ok() {
                    wrong.push(format!("refused: {text}   ({why})"));
                }
                continue;
            }
        };
        compared += 1;
        let want = match meaning(&text) {
            Ok(list) => (1..).zip(&docs).filter(|(_, d)| list.finds(d)).map(|(id, _)| id).collect(),
            Err(why) => {
                wrong.push(format!("taken: {text}   ({why})"));
                continue;
            }
        };
        if got != want {
            wrong.push(format!("finds {} and not {}: {text}", got.len(), want.len()));
        } else if found(&engine, &text, false).unwrap() != got {
            wrong.push(format!("finds something else without strict_syntax: {text}"));
        }
    }
    wrong.sort_by_key(String::len);
    assert!(
        wrong.is_empty(),
        "{} of {compared} ({refused} refused): {:#?}",
        wrong.len(),
        &wrong[..wrong.len().min(40)]
    );
    assert!(compared > 4_500 && refused > 1_500, "{compared} {refused}");
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

/// "In excluded parentheses every word is left out, whatever signs stand there." So none of them is ever
/// looked for.
#[test]
fn excluded_parentheses_leave_out_each_word_in_them() {
    let (dir, engine, docs) = index("excluded");
    let random = &mut Random(std::env::var("SEED").map_or(3, |s| s.parse().unwrap()));
    let (mut compared, mut wrong) = (0, Vec::new());
    for _ in 0..rounds(4_000) {
        let (mut inside, mut out) = (String::new(), Vec::new());
        for i in 0..=random.below(4) {
            let sign =
                random.one(&[" ", " AND ", " OR ", "|", " -", " NOT ", " AND -", " @title "]);
            // Only a field at the start holds.
            inside += if i > 0 || !sign.contains('@') { sign } else { " " };
            let part = random.part();
            let read = meaning(part).unwrap_or_default().sides;
            out.extend(read.into_iter().flat_map(|side| side.1).filter(|p| !p.is_everything()));
            let (open, close) = random.one(&["()", "  ", "  ", "  "]).split_at(1);
            inside += &[open, part, close].concat();
        }
        for x in ["red", "blue tin", "mu*", "\"red mug\"", "mu* AND blue", "(re* OR tin)", "*"] {
            let list = List { sides: meaning(x).unwrap().sides, none: out.clone() };
            let want: BTreeSet<u64> =
                (1..).zip(&docs).filter(|(_, d)| list.finds(d)).map(|(id, _)| id).collect();
            for text in [format!("{x} -({inside})"), format!("NOT ({inside} ) {x}")] {
                compared += 1;
                if found(&engine, &text, false) != Ok(want.clone()) {
                    wrong.push(text);
                }
            }
        }
    }
    wrong.sort_by_key(String::len);
    let some = &wrong[..wrong.len().min(30)];
    assert!(wrong.is_empty(), "{} of {compared}: {some:#?}", wrong.len());
    assert!(compared > 40_000, "{compared}");
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

/// "A sign that does nothing is passed over by itself": a parenthesis without a partner changes nothing
/// around it, and `strict_syntax` refuses it.
#[test]
fn a_parenthesis_without_a_partner_is_passed_over_by_itself() {
    let (dir, engine, _) = index("lone");
    let random = &mut Random(std::env::var("SEED").map_or(5, |s| s.parse().unwrap()));
    let mut compared = 0;
    for _ in 0..rounds(4_000) {
        let text = random.list(2);
        let Ok(want) = found(&engine, &text, true) else { continue };
        for with in [format!(") {text}"), format!("{text} ("), format!("{text})")] {
            compared += 1;
            assert_eq!(found(&engine, &with, false).as_ref(), Ok(&want), "{with}");
            assert!(found(&engine, &with, true).is_err(), "{with}");
        }
    }
    assert!(compared > 3_000, "{compared}");
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

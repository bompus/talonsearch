//! The text that a reader of an HTML page sees: without tags, scripts, styles and comments, and with
//! the sign for each name such as `&amp;`.
//!
//! Any text goes in, also broken HTML and what strangers write. It takes time in proportion to its
//! length, and what cannot be a tag stays as text, so nothing after a mistake is lost.

use memchr::{memchr, memchr2, memmem};
use std::borrow::Cow;

/// The names of signs in the HTML standard, sorted, without `Tab` and `NewLine`. A `;` after a name
/// says that it does not count without one. Made from <https://html.spec.whatwg.org/entities.json>.
const NAMES: &str = include_str!("html_names.txt");
/// Where the names with each first letter begin. The place for the letter after it is where they end.
static FIRST: [u16; 129] = {
    let names = NAMES.as_bytes();
    let mut first = [0; 129];
    let mut letter = 0;
    let mut at = 0;
    while at < names.len() {
        if at == 0 || names[at - 1] == b'\n' {
            while letter <= names[at] as usize {
                first[letter] = at as u16;
                letter += 1;
            }
        }
        at += 1;
    }
    while letter < first.len() {
        first[letter] = names.len() as u16;
        letter += 1;
    }
    first
};
const LONGEST_NAME: usize = 31;
/// The longest of the old names that count without a `;`.
const LONGEST_OLD_NAME: usize = 6;

/// What `html` shows. White space around a tag that parts words becomes one space.
pub(crate) fn to_text(html: &str) -> Cow<'_, str> {
    if memchr2(b'<', b'&', html.as_bytes()).is_none() {
        return Cow::Borrowed(html);
    }
    let mut page = Page {
        html,
        out: String::with_capacity(html.len()),
        gap: false,
        trust_quotes: true,
        comment_end: Some(0),
        unclosed: [false; 2],
    };
    page.read();
    Cow::Owned(page.out)
}

/// Decodes HTML named and numeric character references in text content using the full WHATWG
/// entity table, leaving unknown references literal.
pub fn decode_entities(text: &str) -> Cow<'_, str> {
    decode_entities_inner(text, false)
}

/// Decodes HTML named and numeric character references in an attribute value using the full
/// WHATWG entity table (honoring HTML5 attribute rules for semicolon-less legacy names).
pub fn decode_attr_entities(text: &str) -> Cow<'_, str> {
    decode_entities_inner(text, true)
}

fn decode_entities_inner(text: &str, in_attribute: bool) -> Cow<'_, str> {
    if memchr(b'&', text.as_bytes()).is_none() {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(n) = memchr(b'&', &bytes[at..]) {
        out.push_str(&text[at..at + n]);
        at += n;
        let rest = &text[at + 1..];
        let decoded = match rest.strip_prefix('#') {
            Some(number) => numbered(number).map(|(c, len)| (Sign::One(c), len + 1)),
            None => named(rest).filter(|(_, len)| {
                if !in_attribute || rest.as_bytes().get(*len - 1) == Some(&b';') {
                    return true;
                }
                !rest.as_bytes().get(*len).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'=')
            }),
        };
        if let Some((sign, len)) = decoded {
            match sign {
                Sign::Many(s) => out.push_str(s),
                Sign::One(c) if in_attribute => out.push(c),
                Sign::One(c) => match c {
                    '\u{ad}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{2060}' | '\u{feff}' => {}
                    '\u{a0}' => out.push(' '),
                    '\n' | '\r' | '\t' => out.push(c),
                    c if c.is_control() => out.push(' '),
                    c => out.push(c),
                },
            }
            at += 1 + len;
        } else {
            out.push('&');
            at += 1;
        }
    }
    out.push_str(&text[at..]);
    Cow::Owned(out)
}

struct Page<'a> {
    html: &'a str,
    out: String,
    /// A tag that parts words came after the last text.
    gap: bool,
    /// Until a tag with quotes has no end.
    trust_quotes: bool,
    /// The first end of a comment at or after the last place looked at, or `None` without another.
    comment_end: Option<usize>,
    /// Whether a script, or a style, is known not to end.
    unclosed: [bool; 2],
}

/// Elements within a line of text. Any other parts the words around it.
const fn is_inline(name: &[u8]) -> bool {
    matches!(
        name,
        b"a" | b"abbr"
            | b"acronym"
            | b"b"
            | b"bdi"
            | b"bdo"
            | b"big"
            | b"cite"
            | b"code"
            | b"data"
            | b"del"
            | b"dfn"
            | b"em"
            | b"font"
            | b"i"
            | b"ins"
            | b"kbd"
            | b"label"
            | b"mark"
            | b"nobr"
            | b"q"
            | b"s"
            | b"samp"
            | b"small"
            | b"span"
            | b"strike"
            | b"strong"
            | b"sub"
            | b"sup"
            | b"time"
            | b"tt"
            | b"u"
            | b"var"
            | b"wbr"
    )
}

impl Page<'_> {
    fn read(&mut self) {
        let html = self.html;
        let mut at = 0;
        while let Some(n) = memchr2(b'<', b'&', &html.as_bytes()[at..]) {
            self.text(&html[at..at + n]);
            at += n;
            let after = if html.as_bytes()[at] == b'<' { self.tag(at) } else { self.sign(at) };
            at = after.unwrap_or_else(|| {
                self.text(&html[at..=at]);
                at + 1
            });
        }
        self.text(&html[at..]);
    }

    fn text(&mut self, mut text: &str) {
        if self.gap {
            text = text.trim_ascii_start();
            if text.is_empty() {
                return;
            }
            self.gap = false;
            if !self.out.is_empty() {
                self.out.push(' ');
            }
        }
        self.out.push_str(text);
    }

    fn part_words(&mut self) {
        self.out.truncate(self.out.trim_ascii_end().len());
        self.gap = true;
    }

    /// Leaves out what the `<` at `at` begins and returns where that ends, or `None` for text.
    fn tag(&mut self, at: usize) -> Option<usize> {
        let bytes = self.html.as_bytes();
        let rest = &bytes[at..];
        if rest.starts_with(b"<!--") {
            return Some(self.comment(at));
        }
        if rest.starts_with(b"<![CDATA[") {
            return Some(at + 9);
        }
        let start = at + 1 + usize::from(matches!(rest.get(1), Some(b'/' | b'!' | b'?')));
        if !bytes.get(start)?.is_ascii_alphabetic() {
            return None;
        }
        let end = self.tag_end(start)?;
        if start == at + 2 && rest[1] != b'/' {
            return Some(end);
        }
        let mut name = [0; 8];
        let mut len = 0;
        for b in bytes[start..end].iter().take_while(|b| !b" \t\n\r\x0c/>".contains(b)) {
            // A longer name is none of those asked for below.
            if len == name.len() {
                len = 0;
                break;
            }
            name[len] = b.to_ascii_lowercase();
            len += 1;
        }
        let name = &name[..len];
        if !is_inline(name) {
            self.part_words();
        }
        if start == at + 1 && matches!(name, b"script" | b"style") {
            return Some(self.closing_tag(name, end).unwrap_or(end));
        }
        Some(end)
    }

    /// Where a comment ends. Of one without an end, or with another one in it, only the sign that
    /// begins it is left out.
    fn comment(&mut self, at: usize) -> usize {
        let inside = at + 4;
        for short in [">", "->"] {
            if self.html[inside..].starts_with(short) {
                return inside + short.len();
            }
        }
        if self.comment_end.is_some_and(|end| end < inside) {
            let end = memmem::find(&self.html.as_bytes()[inside..], b"-->");
            self.comment_end = end.map(|n| inside + n);
        }
        match self.comment_end {
            Some(end) if memmem::find(&self.html.as_bytes()[inside..end], b"<!--").is_none() => {
                end + 3
            }
            _ => inside,
        }
    }

    /// The place after the `>` of a tag. `None` if another `<` comes first, or nothing at all.
    fn tag_end(&mut self, start: usize) -> Option<usize> {
        let bytes = self.html.as_bytes();
        let mut at = start;
        // What came last, apart from white space.
        let mut before = 0;
        let mut passed_a_tag = false;
        while let Some(&b) = bytes.get(at) {
            match b {
                b'>' => return Some(at + 1),
                b'<' => break,
                b'"' | b'\'' if before == b'=' && self.trust_quotes => {
                    let Some(len) = memchr(b, &bytes[at + 1..]) else {
                        passed_a_tag = true;
                        break;
                    };
                    let value = &bytes[at + 1..at + 1 + len];
                    if let Some(n) = memchr2(b'<', b'>', value) {
                        // `<a href="x>more <b class="y">`: the first quote has no end, and here is text.
                        if value[n] == b'>' && memchr(b'<', &value[n..]).is_some() {
                            return Some(at + 1 + n + 1);
                        }
                        passed_a_tag = true;
                    }
                    at += 1 + len;
                }
                _ => {}
            }
            if !b.is_ascii_whitespace() {
                before = b;
            }
            at += 1;
        }
        // Each tag that was passed inside the quotes would be read as far as this one. So from now on
        // quotes mean nothing, and no tag is read past the next `<`.
        if passed_a_tag {
            self.trust_quotes = false;
            return self.tag_end(start);
        }
        None
    }

    /// The place after `</script>` or `</style>`.
    fn closing_tag(&mut self, name: &[u8], from: usize) -> Option<usize> {
        let kind = usize::from(name == b"style");
        if self.unclosed[kind] {
            return None;
        }
        let bytes = self.html.as_bytes();
        let mut at = from;
        while let Some(n) = memchr(b'<', &bytes[at..]) {
            at += n + 1;
            let Some(rest) = bytes[at..].strip_prefix(b"/") else { continue };
            let Some((found, rest)) = rest.split_at_checked(name.len()) else { break };
            if found.eq_ignore_ascii_case(name)
                && rest.first().is_none_or(|b| b" \t\n\r\x0c/>".contains(b))
            {
                let end = at + 1 + name.len();
                return Some(self.tag_end(end).unwrap_or(end));
            }
        }
        self.unclosed[kind] = true;
        None
    }

    /// Writes the sign that the `&` at `at` begins the name or number of, and returns where that
    /// ends, or `None` for text.
    fn sign(&mut self, at: usize) -> Option<usize> {
        let rest = &self.html[at + 1..];
        let (sign, len) = match rest.strip_prefix('#') {
            Some(number) => numbered(number).map(|(c, len)| (Sign::One(c), len + 1))?,
            None => named(rest)?,
        };
        match sign {
            Sign::Many(text) => self.text(text),
            Sign::One(c) => match c {
                // Not seen, and it would part a word.
                '\u{ad}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{2060}' | '\u{feff}' => {}
                '\u{a0}' => self.text(" "),
                c if c.is_control() => self.text(" "),
                c => self.text(c.encode_utf8(&mut [0; 4])),
            },
        }
        Some(at + 1 + len)
    }
}

enum Sign {
    One(char),
    Many(&'static str),
}

/// The sign for what follows `&#`, and how long that is.
fn numbered(text: &str) -> Option<(char, usize)> {
    let hex = text.starts_with(['x', 'X']);
    let radix = if hex { 16 } else { 10 };
    let digits = &text[usize::from(hex)..];
    let mut value = 0u32;
    let mut len = 0;
    for digit in digits.bytes().map_while(|b| char::from(b).to_digit(radix)) {
        value = value.saturating_mul(radix).saturating_add(digit);
        len += 1;
    }
    if len == 0 {
        return None;
    }
    let semicolon = digits.as_bytes().get(len) == Some(&b';');
    let c = match value {
        // Windows' signs, which old programs numbered like this.
        0x80..=0x9f => WINDOWS_1252[value as usize - 0x80],
        0 => char::REPLACEMENT_CHARACTER,
        _ => char::from_u32(value).unwrap_or(char::REPLACEMENT_CHARACTER),
    };
    Some((c, usize::from(hex) + len + usize::from(semicolon)))
}

const WINDOWS_1252: [char; 32] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}',
    '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
];

/// The sign for what follows `&`, and how long its name is.
fn named(text: &str) -> Option<(Sign, usize)> {
    // The common references with a semicolon, spelled so the table search below is unchanged.
    for (prefix, sign) in [
        ("amp;", Sign::One('&')),
        ("lt;", Sign::One('<')),
        ("gt;", Sign::One('>')),
        ("quot;", Sign::One('"')),
        ("apos;", Sign::One('\'')),
        ("nbsp;", Sign::One('\u{a0}')),
    ] {
        if text.starts_with(prefix) {
            return Some((sign, prefix.len()));
        }
    }
    let is_name = |b: &u8| b.is_ascii_alphanumeric();
    let len = text.bytes().take(LONGEST_NAME + 1).take_while(is_name).count();
    let sign = |value: &'static str| {
        let mut chars = value.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => Sign::One(c),
            _ => Sign::Many(value),
        }
    };
    if text.as_bytes().get(len) == Some(&b';') {
        if matches!(&text[..len], "NewLine" | "Tab") {
            return Some((Sign::One(' '), len + 1));
        }
        if let Some((value, _)) = lookup(&text[..len]) {
            return Some((sign(value), len + 1));
        }
    }
    (2..=len.min(LONGEST_OLD_NAME)).rev().find_map(|len| {
        lookup(&text[..len]).filter(|(_, old)| *old).map(|(value, _)| (sign(value), len))
    })
}

/// The value of a name, and whether the name counts without a `;`.
fn lookup(name: &str) -> Option<(&'static str, bool)> {
    let letter = usize::from(*name.as_bytes().first()? & 0x7f);
    let (mut low, mut high) = (usize::from(FIRST[letter]), usize::from(FIRST[letter + 1]));
    let is_end = |b: &u8| *b == b'\n';
    while low < high {
        // The line around the middle. Its first and last byte are never inside a sign.
        let middle = low + (high - low) / 2;
        let bytes = NAMES.as_bytes();
        let start = bytes[low..middle].iter().rposition(is_end).map_or(low, |n| low + n + 1);
        let end = bytes[start..].iter().position(is_end).map_or(bytes.len(), |n| start + n);
        let line = &NAMES[start..end];
        let (known, value) = line.split_at(line.find([' ', ';']).unwrap_or(line.len()));
        match name.cmp(known) {
            std::cmp::Ordering::Less => high = start,
            std::cmp::Ordering::Greater => low = end + 1,
            std::cmp::Ordering::Equal => return Some((&value[1..], value.starts_with(' '))),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn shows_what_a_page_shows() {
        for (html, text) in [
            ("no markup, 1 > 0", "no markup, 1 > 0"),
            ("<p>One</p><p>Two</p>", "One Two"),
            ("\n<ul>\n  <li>One</li>\n  <li>Two</li>\n</ul>\n", "One Two"),
            ("line<br>next<br/>last<BR >end", "line next last end"),
            ("H<sub>2</sub>O and <b>bo</b>ld", "H2O and bold"),
            ("super<wbr>long co&shy;operate zero&#8203;width", "superlong cooperate zerowidth"),
            ("a <!-- <p>not this</p> --> b<!-->c<!--->d", "a  bcd"),
            ("<style>p > a { }</style>x<SCRIPT src='a'>if (a</b>c) '</p>'</Script >y", "x y"),
            ("<a title=\"1 > 0\" data-x='<i>x</i>'>link</a>", "link"),
            ("<!DOCTYPE html><?xml version=\"1.0\"?><html>x", "x"),
            ("<![CDATA[kept]]>", "kept]]>"),
            ("<my-long-element>a</my-long-element>b", "a b"),
        ] {
            assert_eq!(to_text(html), text, "{html}");
        }
    }

    #[test]
    fn reads_names_and_numbers_of_signs() {
        for (html, text) in [
            ("a &amp; b &lt;b&gt; &quot;c&quot;", "a & b <b> \"c\""),
            ("5&period;50&dollar; caf&eacute; &hellip;", "5.50$ café …"),
            ("it&#8217;s it&#x2019;s it&#X2019s it&#146;s", "it’s it’s it’s it’s"),
            (
                "AT&T R&D a&b;c &unknown; & &; &# &#x; &#xg;",
                "AT&T R&D a&b;c &unknown; & &; &# &#x; &#xg;",
            ),
            ("&copy2026 &notit; &notin; &ampamp;", "©2026 ¬it; ∉ &amp;"),
            ("&#0;&#xD800;&#99999999999999999999;", "\u{fffd}\u{fffd}\u{fffd}"),
            ("a&nbsp;b&NewLine;c&#10;d&Tab;e", "a b c d e"),
            ("&fjlig; &NotEqualTilde; &CounterClockwiseContourIntegral;", "fj ≂̸ ∳"),
            // Decoded once: this page explains how to write a tag.
            ("&amp;lt;b&amp;gt;", "&lt;b&gt;"),
        ] {
            assert_eq!(to_text(html), text, "{html}");
        }
    }

    #[test]
    fn broken_html_keeps_the_rest() {
        for (html, text) in [
            ("a < b, c <3 and x<y then", "a < b, c <3 and x<y then"),
            ("if x<y then</p><p>more", "if x<y then more"),
            ("<p>one <a href=\"x>two</a> <b class=\"y\">three</b>", "one two three"),
            ("<a href=\"x>two</a> three", "two three"),
            ("it's <b>5' 3\"</b> <i a=\">x", "it's 5' 3\" x"),
            ("one <!-- two", "one  two"),
            ("one <!-- two <!-- three --> four", "one  two  four"),
            ("<script>one", "one"),
            ("<style>one</styles> <script>x</script", "one"),
            ("<script>x</script two <b>three</b>", "two three"),
            (r#"<script>const s = "</script" + ">"; hidden();</script><p>ok</p>"#, "ok"),
            (r#"<style>.a { content: "</style"; color: red }</style><p>ok</p>"#, "ok"),
            ("<script>x = '</script-template>'; hidden();</script><p>ok</p>", "ok"),
            ("<b", "<b"),
            ("<", "<"),
            ("</", "</"),
            ("</>é<é>&é", "</>é<é>&é"),
        ] {
            assert_eq!(to_text(html), text, "{html}");
        }
    }

    #[test]
    fn the_names_are_sorted_and_all_are_found() {
        let names: Vec<(&str, &str)> =
            NAMES.lines().map(|l| l.split_at(l.find([' ', ';']).unwrap())).collect();
        assert_eq!(names.len(), 2_123);
        assert!(names.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(names.iter().map(|(n, _)| n.len()).max(), Some(LONGEST_NAME));
        let old = names.iter().filter(|(_, v)| v.starts_with(' '));
        assert_eq!(old.clone().count(), 106);
        assert_eq!(old.map(|(n, _)| n.len()).max(), Some(LONGEST_OLD_NAME));
        for (name, value) in names {
            assert_eq!(lookup(name), Some((&value[1..], value.starts_with(' '))), "{name}");
        }
    }

    /// Pieces that begin something and do not end it are the ones that could be read again and again.
    #[test]
    fn takes_time_in_proportion_to_the_length() {
        const BYTES: usize = 100_000;
        // A busy computer needs some ms for one of these, and 10 seconds or more to read all that
        // comes after each piece.
        let limit = std::time::Duration::from_secs(3);
        for piece in [
            "<",
            "<a ",
            "<a b=\"",
            "<a b='",
            "<a b=\">",
            "<a b='x' =",
            "=\"<a b=\"x\" ",
            "<!--",
            "<!-- x",
            "<script>",
            "<style>",
            "</script",
            "&",
            "&#1",
            "&#x",
            "&notit",
            "&amp",
            "<![CDATA[",
            "</a",
            "<br>",
        ] {
            for end in ["", "<", ">", "\"", "-->", "</script>"] {
                let html = piece.repeat(BYTES / piece.len()) + end;
                let t = Instant::now();
                to_text(&html);
                assert!(t.elapsed() < limit, "{piece:?} and {end:?} took {:?}", t.elapsed());
            }
        }
    }

    /// Any mix of pieces: no panic, and no word outside of a tag is lost unless a comment, script or
    /// style that ends is around it.
    #[test]
    fn mixed_pieces_lose_no_words() {
        let pieces = [
            "<p>", "</p", "<b a=\"", "<b a='", "'", "\"", ">", "<", "&", "&#", ";", "é", " ", "=",
            "<!--", "<br/>",
        ];
        let mut seed = 7u32;
        for _ in 0..5_000 {
            let mut html = String::new();
            for _ in 0..12 {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                html.push_str(pieces[(seed >> 16) as usize % pieces.len()]);
            }
            let text = to_text(&format!("{html}<p>last</p>")).into_owned();
            assert!(text.contains("last"), "{html} gave {text}");
        }
    }
}

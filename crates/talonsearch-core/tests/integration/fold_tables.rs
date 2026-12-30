//! Makes `src/fold/tables.rs`, and fails when the file differs from what this makes:
//!
//! ```sh
//! TALONSEARCH_WRITE_TABLES=1 cargo test -p talonsearch-core --test integration fold_tables::   # write it
//! ```
//!
//! The data are those of the two `unicode-*` crates in `Cargo.lock`, so every machine makes the same.

use std::fmt::Write as _;
use unicode_general_category::{get_general_category, GeneralCategory as G};
use unicode_normalization::char::{canonical_combining_class, compose, decompose_canonical};
use unicode_normalization::UnicodeNormalization;

/// Letters that Unicode does not take apart, with the letter that people type for them.
const STROKES: [(char, char); 12] = [
    ('ø', 'o'),
    ('ǿ', 'o'),
    ('đ', 'd'),
    ('ð', 'd'),
    ('ħ', 'h'),
    ('ı', 'i'),
    ('ł', 'l'),
    ('ŧ', 't'),
    ('ŋ', 'n'),
    ('ſ', 's'),
    ('ẛ', 's'),
    ('ƀ', 'b'),
];

fn parts(c: char) -> Vec<char> {
    let mut parts = Vec::new();
    decompose_canonical(c, |part| parts.push(part));
    parts
}

/// The letter `c` without its marks, if it has any.
fn letter(c: char) -> Option<char> {
    let parts = parts(c);
    (parts.len() > 1).then(|| parts[0])
}

/// Whether `c` is another letter without its marks. `plain` in src/fold.rs has the exceptions.
fn keeps_mark(c: char) -> bool {
    let first = parts(c)[0];
    let is_exception = matches!(c, 'ѐ' | 'ё' | 'آ' | 'أ' | 'إ' | '\u{3d3}' | '\u{3d4}');
    let is_korean = ('가'..='힣').contains(&c);
    c >= '\u{250}'
        && !is_exception
        && !is_korean
        && !first.is_ascii()
        && !('α'..='ω').contains(&first)
}

fn is_small(c: char) -> bool {
    c.to_lowercase().eq([c])
}

fn chars(from: u32, to: u32) -> impl Iterator<Item = char> {
    (from..to).filter_map(char::from_u32)
}

fn escaped(c: char) -> String {
    format!("'\\u{{{:x}}}'", c as u32)
}

fn list(out: &mut String, about: &str, name: &str, of: &str, items: &[String], per_line: usize) {
    write!(out, "\n/// {about}\npub(super) const {name}: [{of}; {}] = [\n", items.len()).unwrap();
    for line in items.chunks(per_line) {
        writeln!(out, "    {},", line.join(", ")).unwrap();
    }
    out.push_str("];\n");
}

/// One byte for each character of `from..to`, and a dot where `of` has none.
fn letters(
    out: &mut String,
    about: &str,
    name: &str,
    from: u32,
    to: u32,
    of: &dyn Fn(char) -> Option<char>,
) {
    let row: Vec<char> = chars(from, to).map(|c| of(c).unwrap_or('.')).collect();
    write!(out, "\n/// {about}\npub(super) const {name}: &[u8; {}] = b\"\\\n", row.len()).unwrap();
    for line in row.chunks(64) {
        writeln!(out, "    {}\\", line.iter().collect::<String>()).unwrap();
    }
    out.push_str("\";\n");
}

fn tables() -> String {
    let mut out = "\
// Made by tests/fold_tables.rs from the Unicode Character Database; do not edit.
// Copyright (c) Unicode, Inc., under the Unicode License v3: packages/LICENSE-third-party.txt.
"
    .to_owned();

    let mut marks: Vec<(u32, u32)> = Vec::new();
    for c in chars(0x300, 0xe_0000) {
        let is_mark = matches!(
            get_general_category(c),
            G::NonspacingMark | G::SpacingMark | G::EnclosingMark
        );
        match marks.last_mut() {
            _ if !is_mark => {}
            Some(last) if last.1 + 1 == c as u32 => last.1 += 1,
            _ => marks.push((c as u32, c as u32)),
        }
    }
    let marks: Vec<String> = marks.iter().map(|(a, b)| format!("({a:#x}, {b:#x})")).collect();
    let about = "The first and the last of each row of marks.";
    list(&mut out, about, "MARKS", "(u32, u32)", &marks, 6);

    let mut classes: Vec<(u32, u32, u8)> = Vec::new();
    for c in chars(0x300, 0xe_0000) {
        let class = canonical_combining_class(c);
        match classes.last_mut() {
            _ if class == 0 => {}
            Some(last) if last.1 + 1 == c as u32 && last.2 == class => last.1 += 1,
            _ => classes.push((c as u32, c as u32, class)),
        }
    }
    let classes: Vec<String> =
        classes.iter().map(|(a, b, class)| format!("({a:#x}, {b:#x}, {class})")).collect();
    let about =
        "The first and the last of each row of marks that Unicode gives a class, and the class.";
    list(&mut out, about, "CLASSES", "(u32, u32, u8)", &classes, 5);

    let latin = |c: char| {
        let stroke = STROKES.iter().find(|(from, _)| *from == c).map(|(_, to)| *to);
        stroke.or_else(|| letter(c)).filter(|l| l.is_ascii() && is_small(c))
    };
    let greek = |c: char| {
        let place = letter(c).filter(|l| is_small(c) && ('α'..='ω').contains(l))? as u32 - 0x3b1;
        char::from_u32(u32::from(b'A') + place)
    };
    let about = "The plain letters for those from U+00C0 on. A dot stands for none.";
    letters(&mut out, about, "LATIN", 0xc0, 0x240, &latin);
    letters(&mut out, "The same from U+1E00 on.", "LATIN_MORE", 0x1e00, 0x1f00, &latin);
    let about = "The same from U+0390 on, with `A` for alpha and so on.";
    letters(&mut out, about, "GREEK", 0x390, 0x3d0, &greek);
    letters(&mut out, "The same from U+1F00 on.", "GREEK_MORE", 0x1f00, 0x2000, &greek);

    let mut whole = Vec::new();
    for c in chars(0xc0, 0x2000).filter(|&c| is_small(c) && canonical_combining_class(c) == 0) {
        let parts = parts(c);
        if parts.len() < 2 || keeps_mark(c) || !std::iter::once(c).nfc().eq([c]) {
            continue;
        }
        let marks: Vec<String> = parts[1..].iter().map(|m| escaped(*m)).collect();
        let marks = marks.concat().replace('\'', "");
        whole.push(format!("{}{marks}={c} ", parts[0]));
    }
    out.push_str("\n/// Letters that lose their marks: the plain letter, its marks in the order of Unicode, `=`,\n");
    out.push_str("/// and all in one character. A space is before and behind each.\n");
    out.push_str("pub(super) const WHOLE: &str = \"\\\n    \\x20\\\n");
    for line in whole.chunks(6) {
        writeln!(out, "    {}\\", line.concat()).unwrap();
    }
    out.push_str("\";\n");

    let hebrew = 0xfb1d..0xfb4f;
    let (mut pairs, mut pointed) = (Vec::new(), Vec::new());
    for c in chars(0x250, 0xe_0000).filter(|c| c.is_alphanumeric() && is_small(*c)) {
        let parts = parts(c);
        if parts.len() < 2 || !keeps_mark(c) {
            continue;
        }
        if hebrew.contains(&(c as u32)) {
            pointed.push(format!("({}, {})", escaped(c), escaped(parts[0])));
            continue;
        }
        let (mark, before) = parts.split_last().unwrap();
        let before = before[1..].iter().fold(before[0], |a, b| compose(a, *b).unwrap());
        pairs.push((*mark, before, c));
    }
    pairs.sort_unstable();
    // `push` looks for a pair only at these.
    assert!(pairs.iter().all(|p| canonical_combining_class(p.0) > 0 || p.0 > '\u{900}'));
    let all = |&(a, b, c): &(char, char, char)| {
        format!("({}, {}, {})", escaped(a), escaped(b), escaped(c))
    };
    let pairs: Vec<String> = pairs.iter().map(all).collect();
    let about =
        "Letters that keep their mark, in order: the mark, the letter without it, and both in one.";
    list(&mut out, about, "PAIRS", "(char, char, char)", &pairs, 3);
    let about = "Hebrew letters that are one character with a point, and without it.";
    list(&mut out, about, "HEBREW", "(char, char)", &pointed, 4);
    out
}

#[test]
fn the_tables_are_those_that_this_makes() {
    let file = concat!(env!("CARGO_MANIFEST_DIR"), "/src/fold/tables.rs");
    let made = tables();
    if std::env::var_os("TALONSEARCH_WRITE_TABLES").is_some() {
        std::fs::write(file, &made).unwrap();
    }
    let has = std::fs::read_to_string(file).unwrap().replace("\r\n", "\n");
    assert!(has == made, "{file} is out of date; the first lines of this test say how to write it");
}

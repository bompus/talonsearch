//! A small RFC 4180 reader: quoted fields may hold commas, quotes and line breaks.

use crate::config::fail;
use std::io::{self, BufRead};

pub(crate) struct Reader<R> {
    src: R,
    line: usize,
    first: bool,
}

impl<R: BufRead> Reader<R> {
    pub(crate) const fn new(src: R) -> Self {
        Self { src, line: 0, first: true }
    }

    /// Line number of the last row's final line.
    pub(crate) const fn line(&self) -> usize {
        self.line
    }

    /// Returns the next row, skipping blank lines.
    pub(crate) fn next_row(&mut self) -> io::Result<Option<Vec<String>>> {
        let mut raw = Vec::new();
        loop {
            let before = raw.len();
            if crate::import_line(
                &mut self.src,
                &mut raw,
                self.line + 1,
                crate::IMPORT_RECORD_BYTES,
            )? == 0
            {
                if before == 0 {
                    return Ok(None);
                }
                return Err(fail(format!("line {}: quoted value is never closed", self.line)));
            }
            self.line += 1;
            if std::mem::take(&mut self.first) && raw.starts_with(b"\xEF\xBB\xBF") {
                raw.drain(..3);
            }
            // An odd number of quotes means a quoted value continues on the next line.
            if raw[before..].iter().fold(before != 0, |open, &b| open ^ (b == b'"')) {
                continue;
            }
            if raw.trim_ascii().is_empty() {
                raw.clear();
                continue;
            }
            break;
        }
        let text = std::str::from_utf8(&raw)
            .map_err(|_| fail(format!("line {}: not valid UTF-8", self.line)))?;
        Ok(Some(split_row(text.trim_end_matches(['\n', '\r']))))
    }
}

fn split_row(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                field.push('"');
            }
            '"' => quoted = !quoted,
            ',' if !quoted => out.push(std::mem::take(&mut field)),
            c => field.push(c),
        }
    }
    out.push(field);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quoted_field_continues_through_blank_lines() {
        let lines = "\n".repeat(100_000);
        let csv = format!("\"start{lines}end\",next\n");
        let mut reader = Reader::new(csv.as_bytes());
        assert_eq!(
            reader.next_row().unwrap().unwrap(),
            [format!("start{lines}end"), "next".into()]
        );
        assert_eq!(reader.line(), 100_001);
    }

    #[test]
    fn reads_quotes_newlines_and_blank_lines() {
        let text = "\u{feff}id,name\r\n1,\"a \"\"b\"\", c\"\n\n2,\"two\nlines\"\n3,";
        let mut r = Reader::new(text.as_bytes());
        let mut rows = Vec::new();
        while let Some(row) = r.next_row().unwrap() {
            rows.push(row);
        }
        assert_eq!(rows, [["id", "name"], ["1", "a \"b\", c"], ["2", "two\nlines"], ["3", ""]]);
        assert_eq!(r.line(), 6);
        assert!(Reader::new("a,\"b".as_bytes()).next_row().is_err());
    }
}

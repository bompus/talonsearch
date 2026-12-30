//! `talonsearch index-site`: extract static HTML and Markdown pages into a TalonSearch index
//! (or JSON / NDJSON) without external dependencies.

use crate::backup::{names_in, private};
use crate::config::{fail, in_use, refuse_foreign};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;
use talonsearch_core::{FieldList, IndexSchema, StemmerMode, TalonEngine};

/// Maximum bytes read from any single HTML or Markdown file (16 MiB).
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Number of documents written per `upsert_batch_live` call.
const INDEX_BATCH_SIZE: usize = 5_000;

/// Options for `talonsearch index-site`.
#[derive(Debug, Clone)]
pub(crate) struct SiteOptions {
    pub site_dir: PathBuf,
    pub out_dir: Option<PathBuf>,
    pub base_url: Option<String>,
    pub exclude: Vec<String>,
    pub language: StemmerMode,
    pub sections: bool,
    pub force: bool,
    pub ndjson: Option<String>,
    pub json: bool,
}

/// One extracted page or section document matching [`site_schema`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SiteDoc {
    pub id: String,
    pub title: String,
    pub section: String,
    pub code: String,
    pub body: String,
    pub url: String,
    pub page_url: String,
}

/// Result of walking and extracting a site directory.
#[derive(Debug, Clone)]
pub(crate) struct ExtractedSite {
    pub pages: usize,
    pub skipped_large: usize,
    pub docs: Vec<SiteDoc>,
}

/// Summary returned after running `index-site`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SiteSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ndjson: Option<String>,
    pub pages: usize,
    pub documents: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub skipped_large: usize,
    pub language: StemmerMode,
    pub sections: bool,
    pub elapsed_ms: u64,
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde skip_serializing_if passes &T")]
const fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Schema used by `talonsearch index-site`.
pub(crate) fn site_schema(language: StemmerMode) -> IndexSchema {
    let fields = FieldList::new([
        ("id", "text_id"),
        ("title", "title"),
        ("section", "title"),
        ("code", "code"),
        ("body", "text"),
        ("url", "filter"),
        ("page_url", "filter"),
    ])
    .unwrap_or_else(|e| unreachable!("built-in site schema is valid: {e}"));
    IndexSchema { fields, language, ..IndexSchema::default() }
}

/// Parses a `--language` value into a [`StemmerMode`].
pub(crate) fn parse_language(raw: &str) -> io::Result<StemmerMode> {
    let lowered = raw.trim().to_ascii_lowercase();
    let mode: StemmerMode = serde_json::from_value(Value::String(lowered)).map_err(|_| {
        fail(format!(
            "unknown --language {raw:?}; expected a supported language such as `english`, `french`, `german`, `spanish`, or `none`"
        ))
    })?;
    if !mode.is_supported() {
        return Err(fail(format!(
            "language `{raw}` is not included in this build; use `english` or `none`"
        )));
    }
    Ok(mode)
}

/// Runs `talonsearch index-site`, writing the index and/or JSON/NDJSON outputs.
pub(crate) fn run(opts: &SiteOptions) -> io::Result<Option<SiteSummary>> {
    let began = Instant::now();
    let extracted = collect_site_docs(
        &opts.site_dir,
        opts.base_url.as_deref(),
        &opts.exclude,
        opts.sections,
        MAX_FILE_BYTES,
    )?;

    if opts.json {
        let mut out = io::stdout().lock();
        serde_json::to_writer_pretty(&mut out, &extracted.docs).map_err(io::Error::other)?;
        writeln!(out)?;
        out.flush()?;
        let ms = began.elapsed().as_millis();
        let unit = if opts.sections { "sections" } else { "documents" };
        talonsearch_core::log!(
            "talonsearch: extracted {} pages ({} {unit}) in {ms}ms",
            extracted.pages,
            extracted.docs.len()
        );
        return Ok(None);
    }

    let ndjson_to_stdout = opts.ndjson.as_deref() == Some("-");
    if let Some(ndjson_path) = &opts.ndjson {
        write_ndjson(ndjson_path, &extracted.docs, opts.force)?;
    }

    if let Some(out_dir) = &opts.out_dir {
        write_index(out_dir, &extracted.docs, opts.language, opts.force)?;
    }

    let elapsed_ms = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX);
    let unit = if opts.sections { "sections" } else { "documents" };
    if let Some(out_dir) = &opts.out_dir {
        talonsearch_core::log!(
            "talonsearch: indexed {} pages ({} {unit}) into {} in {elapsed_ms}ms",
            extracted.pages,
            extracted.docs.len(),
            out_dir.display()
        );
    } else if let Some(ndjson_path) = &opts.ndjson {
        talonsearch_core::log!(
            "talonsearch: wrote {} pages ({} {unit}) to {ndjson_path} in {elapsed_ms}ms",
            extracted.pages,
            extracted.docs.len()
        );
    }

    if ndjson_to_stdout {
        return Ok(None);
    }

    Ok(Some(SiteSummary {
        out: opts.out_dir.as_ref().map(|p| p.display().to_string()),
        ndjson: opts.ndjson.clone(),
        pages: extracted.pages,
        documents: extracted.docs.len(),
        skipped_large: extracted.skipped_large,
        language: opts.language,
        sections: opts.sections,
        elapsed_ms,
    }))
}

/// Walks `site_dir` deterministically and extracts all supported HTML and Markdown documents.
pub(crate) fn collect_site_docs(
    site_dir: &Path,
    base_url: Option<&str>,
    excludes: &[String],
    sections: bool,
    max_file_bytes: u64,
) -> io::Result<ExtractedSite> {
    let meta = fs::metadata(site_dir)
        .map_err(|e| fail(format!("cannot read site directory {}: {e}", site_dir.display())))?;
    if !meta.is_dir() {
        return Err(fail(format!("{} is not a directory", site_dir.display())));
    }

    let rules: Vec<ExcludeRule> = excludes.iter().filter_map(|p| ExcludeRule::parse(p)).collect();
    let mut files: Vec<(String, PathBuf, FileKind)> = Vec::new();
    walk_dir(site_dir, "", &rules, &mut files)?;

    let mut pages = 0usize;
    let mut skipped_large = 0usize;
    let mut docs = Vec::new();
    let mut seen_ids: HashMap<String, usize> = HashMap::new();

    for (rel_path, abs_path, kind) in files {
        let Some(text) = read_file_capped(&abs_path, &rel_path, max_file_bytes)? else {
            skipped_large += 1;
            continue;
        };
        pages += 1;
        let page_url = build_page_url(&rel_path, kind, base_url);
        let stem = fallback_title_from_rel(&rel_path);
        let mut extracted = match kind {
            FileKind::Html => extract_html(&text, &page_url, &stem, sections),
            FileKind::Markdown => extract_markdown(&text, &page_url, &stem, sections),
        };
        for doc in &mut extracted {
            if let Some(prev_count) = seen_ids.get(&doc.id).copied() {
                let base_id = doc.id.clone();
                let mut suffix = prev_count;
                let mut candidate = format!("{base_id}-{suffix}");
                while seen_ids.contains_key(&candidate) {
                    suffix += 1;
                    candidate = format!("{base_id}-{suffix}");
                }
                seen_ids.insert(base_id, suffix + 1);
                seen_ids.insert(candidate.clone(), 1);
                doc.id = candidate;
            } else {
                seen_ids.insert(doc.id.clone(), 1);
            }
        }
        docs.extend(extracted);
    }

    Ok(ExtractedSite { pages, skipped_large, docs })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Html,
    Markdown,
}

fn file_kind(name: &str) -> Option<FileKind> {
    let ext = Path::new(name).extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm") {
        Some(FileKind::Html)
    } else if ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown") {
        Some(FileKind::Markdown)
    } else {
        None
    }
}

#[derive(Debug, Clone)]
enum ExcludeRule {
    /// Matches a path segment prefix (e.g. `/assets` matches `/assets` and `/assets/...`).
    Prefix(String),
    /// Matches a glob pattern against the full normalized path (with leading `/`).
    PathGlob(String),
    /// Matches a glob pattern against any single path segment (e.g. `*.draft.html`).
    NameGlob(String),
}

impl ExcludeRule {
    fn parse(raw: &str) -> Option<Self> {
        let cleaned = raw.trim().replace('\\', "/");
        if cleaned.is_empty() {
            return None;
        }
        let has_wild = cleaned.contains('*') || cleaned.contains('?');
        if has_wild && !cleaned.contains('/') {
            return Some(Self::NameGlob(cleaned));
        }
        let trimmed = cleaned.trim_end_matches('/');
        let norm = if trimmed.is_empty() {
            "/".to_owned()
        } else if trimmed.starts_with('/') {
            trimmed.to_owned()
        } else {
            format!("/{trimmed}")
        };
        if has_wild {
            Some(Self::PathGlob(norm))
        } else {
            Some(Self::Prefix(norm))
        }
    }

    fn matches(&self, rel_with_slash: &str, file_name: &str) -> bool {
        match self {
            Self::Prefix(prefix) => {
                prefix == "/"
                    || rel_with_slash == prefix
                    || rel_with_slash
                        .strip_prefix(prefix.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            }
            Self::PathGlob(pattern) => glob_match(pattern, rel_with_slash),
            Self::NameGlob(pattern) => glob_match(pattern, file_name),
        }
    }
}

/// Linear-time glob matcher supporting `**` (crosses `/`), `*` (within a segment), and `?`
/// (single non-`/` character).
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    let mut star_crosses_slash = false;

    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            let mut crosses = false;
            while pi < p.len() && p[pi] == '*' {
                if pi + 1 < p.len() && p[pi + 1] == '*' {
                    crosses = true;
                }
                pi += 1;
            }
            // Collapse `/**/` so it can also match zero intermediate segments.
            if crosses && pi < p.len() && p[pi] == '/' && ti > 0 && t[ti - 1] == '/' {
                pi += 1;
            }
            star_pi = Some(pi);
            star_ti = ti;
            star_crosses_slash = crosses;
        } else if pi < p.len() && (p[pi] == t[ti] || (p[pi] == '?' && t[ti] != '/')) {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            if !star_crosses_slash && t[star_ti] == '/' {
                return false;
            }
            star_ti += 1;
            ti = star_ti;
            pi = sp;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn walk_dir(
    dir: &Path,
    rel_prefix: &str,
    excludes: &[ExcludeRule],
    out: &mut Vec<(String, PathBuf, FileKind)>,
) -> io::Result<()> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        // Never follow symlinks so cycles or links outside `<site-dir>` cannot hang or leak.
        if ft.is_symlink() {
            continue;
        }
        let os_name = entry.file_name();
        let Some(name) = os_name.to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if ft.is_dir() && name == "node_modules" {
            continue;
        }
        entries.push((name.to_owned(), entry.path(), ft.is_dir(), ft.is_file()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path, is_dir, is_file) in entries {
        let rel = if rel_prefix.is_empty() { name.clone() } else { format!("{rel_prefix}/{name}") };
        let rel_slash = format!("/{rel}");
        if excludes.iter().any(|rule| rule.matches(&rel_slash, &name)) {
            continue;
        }
        if is_dir {
            walk_dir(&path, &rel, excludes, out)?;
        } else if is_file {
            if let Some(kind) = file_kind(&name) {
                out.push((rel, path, kind));
            }
        }
    }
    Ok(())
}

fn read_file_capped(path: &Path, rel_path: &str, max_bytes: u64) -> io::Result<Option<String>> {
    let file = fs::File::open(path)?;
    if file.metadata()?.len() > max_bytes {
        talonsearch_core::log!(
            "talonsearch: skipping /{rel_path} (exceeds {max_bytes} byte limit)"
        );
        return Ok(None);
    }
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        talonsearch_core::log!(
            "talonsearch: skipping /{rel_path} (exceeds {max_bytes} byte limit)"
        );
        return Ok(None);
    }
    let text = String::from_utf8(buf)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    Ok(Some(text))
}

fn build_page_url(rel_path: &str, kind: FileKind, base_url: Option<&str>) -> String {
    let rel_url = match kind {
        FileKind::Html => {
            if rel_path.eq_ignore_ascii_case("index.html")
                || rel_path.eq_ignore_ascii_case("index.htm")
            {
                "/".to_owned()
            } else if let Some(dir) = strip_suffix_ascii_case(rel_path, "/index.html")
                .or_else(|| strip_suffix_ascii_case(rel_path, "/index.htm"))
            {
                format!("/{dir}/")
            } else {
                format!("/{rel_path}")
            }
        }
        FileKind::Markdown => {
            if rel_path.eq_ignore_ascii_case("index.md")
                || rel_path.eq_ignore_ascii_case("index.markdown")
            {
                "/".to_owned()
            } else if let Some(dir) = strip_suffix_ascii_case(rel_path, "/index.md")
                .or_else(|| strip_suffix_ascii_case(rel_path, "/index.markdown"))
            {
                format!("/{dir}/")
            } else if let Some(stem) = strip_suffix_ascii_case(rel_path, ".md")
                .or_else(|| strip_suffix_ascii_case(rel_path, ".markdown"))
            {
                format!("/{stem}")
            } else {
                format!("/{rel_path}")
            }
        }
    };

    let Some(raw_base) = base_url else {
        return rel_url;
    };
    let trimmed = raw_base.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return rel_url;
    }
    if trimmed.contains("://") || trimmed.starts_with('/') {
        format!("{trimmed}{rel_url}")
    } else {
        format!("/{trimmed}{rel_url}")
    }
}

fn strip_suffix_ascii_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if s.len() >= suffix.len() && s[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix) {
        Some(&s[..s.len() - suffix.len()])
    } else {
        None
    }
}

fn fallback_title_from_rel(rel_path: &str) -> String {
    let p = Path::new(rel_path);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("index");
    if stem.eq_ignore_ascii_case("index") {
        if let Some(parent_name) =
            p.parent().and_then(|parent| parent.file_name()).and_then(|s| s.to_str())
        {
            if !parent_name.is_empty() {
                return parent_name.to_owned();
            }
        }
    }
    stem.to_owned()
}

// ---------------------------------------------------------------------------
// HTML extraction
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct SectionDraft {
    anchor: Option<String>,
    section: String,
    body: String,
    code: String,
}

impl SectionDraft {
    fn is_empty(&self) -> bool {
        self.body.trim().is_empty() && self.code.trim().is_empty()
    }
}

#[derive(Debug, Clone)]
struct ParsedTag<'a> {
    name: String,
    is_end: bool,
    self_closing: bool,
    attrs: &'a str,
}

const fn is_void_tag(name: &str) -> bool {
    matches!(
        name.as_bytes(),
        b"area"
            | b"base"
            | b"br"
            | b"col"
            | b"embed"
            | b"hr"
            | b"img"
            | b"input"
            | b"link"
            | b"meta"
            | b"param"
            | b"source"
            | b"track"
            | b"wbr"
    )
}

const fn is_inline_tag(name: &str) -> bool {
    matches!(
        name.as_bytes(),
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

const fn is_always_skipped_tag(name: &str) -> bool {
    matches!(
        name.as_bytes(),
        b"script" | b"style" | b"noscript" | b"template" | b"svg" | b"nav" | b"footer"
    )
}

const fn is_raw_text_tag(name: &str) -> bool {
    matches!(name.as_bytes(), b"script" | b"style")
}

/// Linear-time scanner over HTML comments, declarations, tags, and text slices.
struct HtmlCursor<'a> {
    html: &'a str,
    pos: usize,
    trust_quotes: bool,
    no_more_comments: bool,
}

enum HtmlToken<'a> {
    Text(&'a str),
    Tag(ParsedTag<'a>, usize), // (tag, byte offset where the tag started)
}

impl<'a> HtmlCursor<'a> {
    const fn new(html: &'a str) -> Self {
        Self { html, pos: 0, trust_quotes: true, no_more_comments: false }
    }

    fn next_token(&mut self) -> Option<HtmlToken<'a>> {
        let bytes = self.html.as_bytes();
        if self.pos >= bytes.len() {
            return None;
        }
        if bytes[self.pos] != b'<' {
            let start = self.pos;
            let next_lt = bytes[start..].iter().position(|&b| b == b'<');
            self.pos = next_lt.map_or(bytes.len(), |off| start + off);
            return Some(HtmlToken::Text(&self.html[start..self.pos]));
        }

        let start = self.pos;
        let rest = &bytes[start..];

        // Comment: `<!-- ... -->`
        if rest.starts_with(b"<!--") {
            self.pos = self.skip_comment(start);
            return self.next_token();
        }
        // CDATA: `<![CDATA[ ... ]]>`
        if rest.starts_with(b"<![CDATA[") {
            let inside = start + 9;
            if let Some(end) = find_bytes(&bytes[inside..], b"]]>") {
                self.pos = inside + end + 3;
                return Some(HtmlToken::Text(&self.html[inside..inside + end]));
            }
            self.pos = inside;
            return self.next_token();
        }
        // Processing instruction or declaration (`<!DOCTYPE ...>`, `<?xml ...?>`).
        if matches!(rest.get(1), Some(b'!' | b'?')) {
            if let Some(end) = self.find_tag_end(start + 2) {
                self.pos = end;
                return self.next_token();
            }
            self.pos = start + 1;
            return Some(HtmlToken::Text("<"));
        }

        let is_end = rest.get(1) == Some(&b'/');
        let name_start = start + 1 + usize::from(is_end);
        if !bytes.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
            self.pos = start + 1;
            return Some(HtmlToken::Text("<"));
        }

        let Some(tag_end) = self.find_tag_end(name_start) else {
            self.pos = start + 1;
            return Some(HtmlToken::Text("<"));
        };

        let mut name_end = name_start;
        while name_end < tag_end - 1 && !b" \t\n\r\x0c/>".contains(&bytes[name_end]) {
            name_end += 1;
        }
        let name = self.html[name_start..name_end].to_ascii_lowercase();
        let raw_attrs = self.html[name_end..tag_end - 1].trim_ascii();
        let (self_closing, attrs) = if !is_end && raw_attrs.ends_with('/') {
            (true, raw_attrs[..raw_attrs.len() - 1].trim_ascii_end())
        } else {
            (false, raw_attrs)
        };
        self.pos = tag_end;
        Some(HtmlToken::Tag(ParsedTag { name, is_end, self_closing, attrs }, start))
    }

    fn skip_comment(&mut self, start: usize) -> usize {
        let inside = start + 4;
        if self.html[inside..].starts_with('>') {
            return inside + 1;
        }
        if self.html[inside..].starts_with("->") {
            return inside + 2;
        }
        if self.no_more_comments {
            return self.html.len();
        }
        if let Some(off) = find_bytes(&self.html.as_bytes()[inside..], b"-->") {
            inside + off + 3
        } else {
            self.no_more_comments = true;
            self.html.len()
        }
    }

    fn find_tag_end(&mut self, from: usize) -> Option<usize> {
        let bytes = self.html.as_bytes();
        let mut i = from;
        let mut before = 0u8;
        let mut saw_unclosed = false;
        while let Some(&b) = bytes.get(i) {
            match b {
                b'>' => return Some(i + 1),
                b'<' => break,
                b'"' | b'\'' if before == b'=' && self.trust_quotes => {
                    if let Some(len) = bytes[i + 1..].iter().position(|&c| c == b) {
                        i += 1 + len;
                    } else {
                        saw_unclosed = true;
                        break;
                    }
                }
                _ => {}
            }
            if !b.is_ascii_whitespace() {
                before = b;
            }
            i += 1;
        }
        if saw_unclosed {
            self.trust_quotes = false;
            return self.find_tag_end(from);
        }
        None
    }

    /// Advances past the matching raw-text closing tag (`</script>` or `</style>`), or to EOF.
    fn skip_raw_text(&mut self, tag_name: &str) {
        let bytes = self.html.as_bytes();
        let name_bytes = tag_name.as_bytes();
        let mut at = self.pos;
        while let Some(off) = bytes[at..].iter().position(|&b| b == b'<') {
            at += off + 1;
            let Some(after_slash) = bytes[at..].strip_prefix(b"/") else {
                continue;
            };
            let Some((found, rest)) = after_slash.split_at_checked(name_bytes.len()) else {
                break;
            };
            if found.eq_ignore_ascii_case(name_bytes)
                && rest.first().is_none_or(|b| b" \t\n\r\x0c/>".contains(b))
            {
                let close_start = at + 1 + name_bytes.len();
                self.pos = self.find_tag_end(close_start).unwrap_or(close_start);
                return;
            }
        }
        self.pos = bytes.len();
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Parses HTML attributes from the slice inside `<tag ...>` and calls `on_attr(name, value)`.
fn parse_attrs(raw: &str, mut on_attr: impl FnMut(&str, Option<&str>)) {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = &raw[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                on_attr(name, Some(""));
                break;
            }
            let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
                let quote = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                let slice = &raw[val_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                slice
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                &raw[val_start..i]
            };
            on_attr(name, Some(val));
        } else if !name.is_empty() {
            on_attr(name, None);
        }
    }
}

fn get_attr(attrs: &str, wanted: &str) -> Option<String> {
    let mut found = None;
    parse_attrs(attrs, |name, val| {
        if found.is_none() && name.eq_ignore_ascii_case(wanted) {
            found = Some(decode_entities(val.unwrap_or("")));
        }
    });
    found
}

fn has_ignore_attr(attrs: &str) -> bool {
    let mut ignored = false;
    parse_attrs(attrs, |name, val| {
        if (name.eq_ignore_ascii_case("data-pagefind-ignore")
            || name.eq_ignore_ascii_case("data-talonsearch-ignore"))
            && !val.is_some_and(|v| v.trim().eq_ignore_ascii_case("false"))
        {
            ignored = true;
        }
    });
    ignored
}

#[derive(Default)]
struct SkipTag(Option<(String, usize)>);

impl SkipTag {
    const fn is_active(&self) -> bool {
        self.0.is_some()
    }

    fn consume(&mut self, tag: &ParsedTag<'_>) -> bool {
        let Some((ref stag, ref mut depth)) = self.0 else {
            return false;
        };
        if tag.name == *stag {
            if tag.is_end {
                *depth -= 1;
                if *depth == 0 {
                    self.0 = None;
                }
            } else if !tag.self_closing && !is_void_tag(&tag.name) {
                *depth += 1;
            }
        }
        true
    }

    fn enter(&mut self, tag: &ParsedTag<'_>) {
        if !tag.self_closing && !is_void_tag(&tag.name) {
            self.0 = Some((tag.name.clone(), 1));
        }
    }
}

fn track_region(
    tag: &ParsedTag<'_>,
    tag_start: usize,
    after_tag: usize,
    active: &mut Option<(usize, usize)>,
) -> Option<(usize, usize)> {
    if !tag.is_end && !tag.self_closing {
        match active {
            Some((_, depth)) => *depth += 1,
            None => *active = Some((after_tag, 1)),
        }
    } else if tag.is_end {
        if let Some((start, depth)) = *active {
            if depth == 1 {
                *active = None;
                return Some((start, tag_start));
            }
            *active = Some((start, depth - 1));
        }
    }
    None
}

/// Extracts `<title>` and `<meta name="description" content="...">` from an HTML document.
fn extract_html_meta(html: &str) -> (String, String) {
    let mut cursor = HtmlCursor::new(html);
    let mut title = String::new();
    let mut description = String::new();
    let mut in_title = false;
    let mut skip = SkipTag::default();

    while let Some(tok) = cursor.next_token() {
        match tok {
            HtmlToken::Text(t) => {
                if in_title && !skip.is_active() {
                    title.push_str(&decode_entities(t));
                }
            }
            HtmlToken::Tag(tag, _) => {
                if skip.consume(&tag) {
                    continue;
                }
                if !tag.is_end && is_raw_text_tag(&tag.name) {
                    cursor.skip_raw_text(&tag.name);
                    continue;
                }
                if !tag.is_end && matches!(tag.name.as_str(), "noscript" | "template" | "svg") {
                    skip.enter(&tag);
                    continue;
                }
                if tag.name == "title" {
                    if tag.is_end {
                        in_title = false;
                    } else if title.is_empty() && !tag.self_closing {
                        in_title = true;
                    }
                } else if !tag.is_end
                    && tag.name == "meta"
                    && description.is_empty()
                    && get_attr(tag.attrs, "name")
                        .is_some_and(|n| n.trim().eq_ignore_ascii_case("description"))
                {
                    if let Some(content) = get_attr(tag.attrs, "content") {
                        description = collapse_ws(&content);
                    }
                }
            }
        }
    }

    (collapse_ws(&title), description)
}

/// Finds primary content slices: `<main>` if present, else `<article>`(s) if present,
/// else `<body>` if present, else the whole HTML document.
fn select_html_regions(html: &str) -> Vec<&str> {
    let mut cursor = HtmlCursor::new(html);
    let mut main_range: Option<(usize, usize)> = None;
    let mut article_ranges: Vec<(usize, usize)> = Vec::new();
    let mut body_range: Option<(usize, usize)> = None;

    let mut skip = SkipTag::default();
    let mut active_main: Option<(usize, usize)> = None;
    let mut active_article: Option<(usize, usize)> = None;
    let mut active_body: Option<(usize, usize)> = None;

    while let Some(tok) = cursor.next_token() {
        let HtmlToken::Tag(tag, tag_start) = tok else {
            continue;
        };
        if skip.consume(&tag) {
            continue;
        }
        if !tag.is_end && is_raw_text_tag(&tag.name) {
            cursor.skip_raw_text(&tag.name);
            continue;
        }
        if !tag.is_end && (is_always_skipped_tag(&tag.name) || has_ignore_attr(tag.attrs)) {
            skip.enter(&tag);
            continue;
        }

        match tag.name.as_str() {
            "main" if main_range.is_none() => {
                if let Some(r) = track_region(&tag, tag_start, cursor.pos, &mut active_main) {
                    main_range = Some(r);
                }
            }
            "article" => {
                if let Some(r) = track_region(&tag, tag_start, cursor.pos, &mut active_article) {
                    article_ranges.push(r);
                }
            }
            "body" if body_range.is_none() => {
                if let Some(r) = track_region(&tag, tag_start, cursor.pos, &mut active_body) {
                    body_range = Some(r);
                }
            }
            _ => {}
        }
    }

    if let Some((start, end)) = main_range {
        return vec![&html[start..end]];
    }
    if let Some((start, _)) = active_main {
        return vec![&html[start..]];
    }
    if let Some((start, _)) = active_article {
        article_ranges.push((start, html.len()));
    }
    if !article_ranges.is_empty() {
        return article_ranges.into_iter().map(|(s, e)| &html[s..e]).collect();
    }
    if let Some((start, end)) = body_range {
        return vec![&html[start..end]];
    }
    if let Some((start, _)) = active_body {
        return vec![&html[start..]];
    }
    vec![html]
}

fn extract_html(
    html: &str,
    page_url: &str,
    fallback_title: &str,
    split_sections: bool,
) -> Vec<SiteDoc> {
    let (meta_title, meta_description) = extract_html_meta(html);
    let regions = select_html_regions(html);

    let mut sections: Vec<SectionDraft> = Vec::new();
    let mut current = SectionDraft::default();
    let mut first_h1 = String::new();

    for region in regions {
        parse_html_region(region, split_sections, &mut first_h1, &mut sections, &mut current);
    }
    sections.push(current);

    let page_title = if !meta_title.is_empty() {
        meta_title
    } else if !first_h1.is_empty() {
        first_h1
    } else {
        fallback_title.to_owned()
    };

    finalize_sections(page_url, &page_title, &meta_description, sections, split_sections)
}

struct ActiveHeading {
    level: u8,
    anchor: Option<String>,
    text: String,
}

fn parse_html_region(
    region: &str,
    split_sections: bool,
    first_h1: &mut String,
    sections: &mut Vec<SectionDraft>,
    current: &mut SectionDraft,
) {
    let mut cursor = HtmlCursor::new(region);
    let mut skip = SkipTag::default();
    let mut code_depth = 0usize;
    let mut heading: Option<ActiveHeading> = None;

    while let Some(tok) = cursor.next_token() {
        match tok {
            HtmlToken::Text(raw_text) => {
                if skip.is_active() {
                    continue;
                }
                let decoded = decode_entities(raw_text);
                if let Some(ref mut h) = heading {
                    h.text.push_str(&decoded);
                } else if code_depth > 0 {
                    current.code.push_str(&decoded);
                } else {
                    current.body.push_str(&decoded);
                }
            }
            HtmlToken::Tag(tag, _) => {
                if skip.consume(&tag) {
                    continue;
                }
                if !tag.is_end && is_raw_text_tag(&tag.name) {
                    cursor.skip_raw_text(&tag.name);
                    continue;
                }
                if !tag.is_end
                    && (is_always_skipped_tag(&tag.name)
                        || tag.name == "head"
                        || has_ignore_attr(tag.attrs))
                {
                    skip.enter(&tag);
                    continue;
                }

                // Headings (`<h1>`, `<h2>`, `<h3>`).
                let h_level = match tag.name.as_str() {
                    "h1" => Some(1),
                    "h2" => Some(2),
                    "h3" => Some(3),
                    _ => None,
                };
                if let Some(level) = h_level {
                    if !tag.is_end && !tag.self_closing && heading.is_none() {
                        let anchor = if split_sections && (level == 2 || level == 3) {
                            get_attr(tag.attrs, "id")
                                .map(|id| id.trim().trim_start_matches('#').to_owned())
                                .filter(|id| !id.is_empty())
                        } else {
                            None
                        };
                        heading = Some(ActiveHeading { level, anchor, text: String::new() });
                        continue;
                    } else if tag.is_end {
                        if let Some(finished) = heading.take_if(|h| h.level == level) {
                            let clean = collapse_ws(&finished.text);
                            if level == 1 && first_h1.is_empty() && !clean.is_empty() {
                                first_h1.clone_from(&clean);
                            }
                            if let Some(anchor) = finished.anchor {
                                if !clean.is_empty() {
                                    sections.push(std::mem::take(current));
                                    current.anchor = Some(anchor);
                                    current.section = clean;
                                    continue;
                                }
                            }
                            if !clean.is_empty() {
                                push_word_sep(&mut current.body);
                                current.body.push_str(&clean);
                                push_word_sep(&mut current.body);
                            }
                            continue;
                        }
                    }
                }

                // Inside a heading, keep inline `<code>` text as part of the heading text.
                if let Some(ref mut h) = heading {
                    if !is_inline_tag(&tag.name) {
                        push_word_sep(&mut h.text);
                    }
                    continue;
                }

                // Code blocks and inline code.
                if matches!(tag.name.as_str(), "pre" | "code") {
                    if !tag.is_end && !tag.self_closing {
                        if code_depth == 0 {
                            push_word_sep(&mut current.body);
                            push_code_sep(&mut current.code);
                        }
                        code_depth += 1;
                    } else if tag.is_end && code_depth > 0 {
                        code_depth -= 1;
                        if code_depth == 0 {
                            push_word_sep(&mut current.body);
                        }
                    }
                    continue;
                }

                if code_depth > 0 {
                    if tag.name == "br" {
                        current.code.push('\n');
                    }
                } else if !is_inline_tag(&tag.name) {
                    push_word_sep(&mut current.body);
                }
            }
        }
    }

    // Flush any unclosed heading at EOF cleanly.
    if let Some(finished) = heading.take() {
        let clean = collapse_ws(&finished.text);
        if finished.level == 1 && first_h1.is_empty() && !clean.is_empty() {
            first_h1.clone_from(&clean);
        }
        if !clean.is_empty() {
            push_word_sep(&mut current.body);
            current.body.push_str(&clean);
        }
    }
}

fn push_word_sep(buf: &mut String) {
    if !buf.is_empty() && !buf.ends_with(char::is_whitespace) {
        buf.push(' ');
    }
}

fn push_code_sep(buf: &mut String) {
    if !buf.is_empty() && !buf.ends_with('\n') {
        buf.push('\n');
    }
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn clean_code(s: &str) -> String {
    let trimmed = s.trim_matches(|c| c == '\n' || c == '\r');
    if trimmed.trim().is_empty() {
        return String::new();
    }
    trimmed.replace("\r\n", "\n").replace('\r', "\n")
}

/// Decodes common named HTML entities as well as decimal (`&#...;`) and hex (`&#x...;`) numeric
/// character references.
fn decode_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(off) = bytes[i..].iter().position(|&b| b == b'&') else {
            out.push_str(&input[i..]);
            break;
        };
        out.push_str(&input[i..i + off]);
        i += off;
        if let Some((decoded, consumed)) = decode_entity_at(&input[i + 1..]) {
            out.push_str(&decoded);
            i += 1 + consumed;
        } else {
            out.push('&');
            i += 1;
        }
    }
    out
}

const WINDOWS_1252: [char; 32] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}',
    '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
];

fn decode_entity_at(after_amp: &str) -> Option<(String, usize)> {
    if let Some(rest) = after_amp.strip_prefix('#') {
        let hex = rest.starts_with(['x', 'X']);
        let radix = if hex { 16 } else { 10 };
        let digits = &rest[usize::from(hex)..];
        let mut value = 0u32;
        let mut len = 0usize;
        for d in digits.bytes().map_while(|b| char::from(b).to_digit(radix)) {
            value = value.saturating_mul(radix).saturating_add(d);
            len += 1;
        }
        if len == 0 {
            return None;
        }
        let semi = usize::from(digits.as_bytes().get(len) == Some(&b';'));
        let ch = match value {
            0x80..=0x9f => WINDOWS_1252[value as usize - 0x80],
            0 => char::REPLACEMENT_CHARACTER,
            _ => char::from_u32(value).unwrap_or(char::REPLACEMENT_CHARACTER),
        };
        let rendered = match ch {
            '\u{ad}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{2060}' | '\u{feff}' => {
                String::new()
            }
            '\u{a0}' => " ".to_owned(),
            c => c.to_string(),
        };
        return Some((rendered, 1 + usize::from(hex) + len + semi));
    }

    let name_len = after_amp.bytes().take(16).take_while(u8::is_ascii_alphanumeric).count();
    if name_len == 0 || after_amp.as_bytes().get(name_len) != Some(&b';') {
        return None;
    }
    let name = &after_amp[..name_len];
    let text = match name {
        "amp" | "AMP" => "&",
        "lt" | "LT" => "<",
        "gt" | "GT" => ">",
        "quot" | "QUOT" => "\"",
        "apos" => "'",
        "nbsp" => " ",
        "mdash" => "\u{2014}",
        "ndash" => "\u{2013}",
        "hellip" => "\u{2026}",
        "copy" | "COPY" => "\u{00a9}",
        "reg" | "REG" => "\u{00ae}",
        "trade" => "\u{2122}",
        "lsquo" => "\u{2018}",
        "rsquo" => "\u{2019}",
        "ldquo" => "\u{201c}",
        "rdquo" => "\u{201d}",
        "laquo" => "\u{00ab}",
        "raquo" => "\u{00bb}",
        "bull" => "\u{2022}",
        "middot" => "\u{00b7}",
        "times" => "\u{00d7}",
        "divide" => "\u{00f7}",
        "plusmn" => "\u{00b1}",
        "deg" => "\u{00b0}",
        "sect" => "\u{00a7}",
        "para" => "\u{00b6}",
        "euro" => "\u{20ac}",
        "pound" => "\u{00a3}",
        "yen" => "\u{00a5}",
        "cent" => "\u{00a2}",
        "larr" => "\u{2190}",
        "rarr" => "\u{2192}",
        "uarr" => "\u{2191}",
        "darr" => "\u{2193}",
        "shy" => "",
        _ => return None,
    };
    Some((text.to_owned(), name_len + 1))
}

// ---------------------------------------------------------------------------
// Markdown extraction
// ---------------------------------------------------------------------------

fn extract_markdown(
    raw: &str,
    page_url: &str,
    fallback_title: &str,
    split_sections: bool,
) -> Vec<SiteDoc> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let (fm_title, fm_description, body_md) = parse_frontmatter(raw);

    let mut sections: Vec<SectionDraft> = Vec::new();
    let mut current = SectionDraft::default();
    let mut first_h1 = String::new();
    let mut seen_slugs: HashMap<String, usize> = HashMap::new();

    // Active fenced code block state: (fence_char, fence_len).
    let mut fence: Option<(u8, usize)> = None;
    let mut in_html_comment = false;

    for raw_line in body_md.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        if let Some((fch, flen)) = fence {
            if is_closing_fence(line, fch, flen) {
                fence = None;
            } else {
                if !current.code.is_empty() && !current.code.ends_with('\n') {
                    current.code.push('\n');
                }
                current.code.push_str(line);
                current.code.push('\n');
            }
            continue;
        }

        if let Some((fch, flen)) = parse_opening_fence(line) {
            push_code_sep(&mut current.code);
            fence = Some((fch, flen));
            continue;
        }

        // Strip multi-line HTML comments in Markdown prose.
        let clean_line = strip_md_html_comments(line, &mut in_html_comment);
        let trimmed = clean_line.trim();
        if trimmed.is_empty() || is_horizontal_rule(trimmed) || is_link_reference_def(trimmed) {
            continue;
        }

        if let Some((level, heading_raw)) = parse_atx_heading(&clean_line) {
            let heading = collapse_ws(&strip_inline_markdown(heading_raw));
            if heading.is_empty() {
                continue;
            }
            if level == 1 {
                if first_h1.is_empty() {
                    first_h1.clone_from(&heading);
                }
                // Keep H1 searchable in body if frontmatter supplied a different title.
                if !fm_title.is_empty() && fm_title != heading {
                    push_word_sep(&mut current.body);
                    current.body.push_str(&heading);
                }
                continue;
            }
            if split_sections && (level == 2 || level == 3) {
                let slug = unique_slug(&github_slug(&heading), &mut seen_slugs);
                sections.push(std::mem::take(&mut current));
                current.anchor = Some(slug);
                current.section = heading;
                continue;
            }
            push_word_sep(&mut current.body);
            current.body.push_str(&heading);
            continue;
        }

        let prose = strip_block_prefix(&clean_line);
        let prose = collapse_ws(&strip_inline_markdown(prose));
        if !prose.is_empty() {
            push_word_sep(&mut current.body);
            current.body.push_str(&prose);
        }
    }
    sections.push(current);

    let page_title = if !fm_title.is_empty() {
        fm_title
    } else if !first_h1.is_empty() {
        first_h1
    } else {
        fallback_title.to_owned()
    };

    finalize_sections(page_url, &page_title, &fm_description, sections, split_sections)
}

/// Strips optional YAML frontmatter (`--- ... ---`), returning `(title, description, rest)`.
fn parse_frontmatter(input: &str) -> (String, String, &str) {
    let Some(first_nl) = input.find('\n') else {
        return (String::new(), String::new(), input);
    };
    let first_line = input[..first_nl].strip_suffix('\r').unwrap_or(&input[..first_nl]);
    if first_line.trim_end_matches([' ', '\t']) != "---" {
        return (String::new(), String::new(), input);
    }

    let mut pos = first_nl + 1;
    let mut title = String::new();
    let mut description = String::new();

    while pos <= input.len() {
        let rest = &input[pos..];
        let (line_len, next_pos) = match rest.find('\n') {
            Some(nl) => (nl, pos + nl + 1),
            None => (rest.len(), input.len() + 1),
        };
        let line = rest[..line_len].strip_suffix('\r').unwrap_or(&rest[..line_len]);
        let trimmed_end = line.trim_end_matches([' ', '\t']);
        if trimmed_end == "---" || trimmed_end == "..." {
            let body_start = next_pos.min(input.len());
            return (title, description, &input[body_start..]);
        }
        // Only match top-level keys (no leading whitespace).
        if !line.starts_with([' ', '\t']) {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim();
                if key == "title" && title.is_empty() {
                    title = collapse_ws(&unquote_yaml_scalar(v));
                } else if key == "description" && description.is_empty() {
                    description = collapse_ws(&unquote_yaml_scalar(v));
                }
            }
        }
        pos = next_pos;
    }

    // Unclosed frontmatter: treat the entire file as normal Markdown.
    (String::new(), String::new(), input)
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let v = raw.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        let inner = &v[1..v.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n' | 't') => out.push(' '),
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return out;
    }
    if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        return v[1..v.len() - 1].replace("''", "'");
    }
    v.to_owned()
}

fn parse_opening_fence(line: &str) -> Option<(u8, usize)> {
    let trimmed = strip_up_to_3_spaces(line);
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b == first).count();
    if len < 3 {
        return None;
    }
    // Backtick info strings cannot contain backticks (CommonMark).
    if first == b'`' && trimmed[len..].contains('`') {
        return None;
    }
    Some((first, len))
}

fn is_closing_fence(line: &str, fch: u8, min_len: usize) -> bool {
    let trimmed = strip_up_to_3_spaces(line);
    let len = trimmed.bytes().take_while(|&b| b == fch).count();
    len >= min_len && trimmed[len..].trim().is_empty()
}

fn strip_up_to_3_spaces(line: &str) -> &str {
    let mut n = 0;
    for b in line.bytes().take(3) {
        if b == b' ' {
            n += 1;
        } else {
            break;
        }
    }
    &line[n..]
}

fn parse_atx_heading(line: &str) -> Option<(u8, &str)> {
    let trimmed = strip_up_to_3_spaces(line);
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &trimmed[hashes..];
    if !after.is_empty() && !after.starts_with([' ', '\t']) {
        return None;
    }
    let mut text = after.trim();
    // Strip optional closing ATX `#` sequence preceded by space/tab.
    let without_end_hashes = text.trim_end_matches('#');
    if without_end_hashes.len() < text.len()
        && (without_end_hashes.is_empty() || without_end_hashes.ends_with([' ', '\t']))
    {
        text = without_end_hashes.trim_end();
    }
    Some((hashes as u8, text))
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let mut chars = trimmed.chars().filter(|c| !c.is_whitespace());
    let Some(first) = chars.next() else {
        return false;
    };
    if !matches!(first, '-' | '*' | '_') {
        return false;
    }
    let mut count = 1usize;
    for c in chars {
        if c != first {
            return false;
        }
        count += 1;
    }
    count >= 3
}

fn is_link_reference_def(trimmed: &str) -> bool {
    if !trimmed.starts_with('[') {
        return false;
    }
    let Some(close) = trimmed.find("]:") else {
        return false;
    };
    close > 1 && !trimmed[1..close].contains('[')
}

fn strip_md_html_comments(line: &str, in_comment: &mut bool) -> String {
    if !*in_comment && !line.contains("<!--") {
        return line.to_owned();
    }
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    loop {
        if *in_comment {
            if let Some(end) = rest.find("-->") {
                rest = &rest[end + 3..];
                *in_comment = false;
            } else {
                break;
            }
        } else if let Some(start) = rest.find("<!--") {
            out.push_str(&rest[..start]);
            rest = &rest[start + 4..];
            *in_comment = true;
        } else {
            out.push_str(rest);
            break;
        }
    }
    out
}

fn strip_block_prefix(mut line: &str) -> &str {
    loop {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix('>') {
            line = rest;
            continue;
        }
        if trimmed.len() >= 2
            && matches!(trimmed.as_bytes()[0], b'-' | b'*' | b'+')
            && matches!(trimmed.as_bytes()[1], b' ' | b'\t')
        {
            line = &trimmed[2..];
            continue;
        }
        // Ordered list marker like `1. ` or `12) `.
        let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && digits <= 9 {
            let after = &trimmed[digits..];
            if after.len() >= 2
                && matches!(after.as_bytes()[0], b'.' | b')')
                && matches!(after.as_bytes()[1], b' ' | b'\t')
            {
                line = &after[2..];
                continue;
            }
        }
        return trimmed;
    }
}

/// Strips inline Markdown syntax (`[text](url)`, `![alt](url)`, `` `code` ``, `**bold**`,
/// `*em*`, `_em_`, `~~strike~~`, and backslash escapes) while preserving snake_case identifiers.
fn strip_inline_markdown(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < chars.len() {
        match chars[i] {
            '\\' if i + 1 < chars.len() && chars[i + 1].is_ascii_punctuation() => {
                out.push(chars[i + 1]);
                i += 2;
            }
            '`' => {
                let mut ticks = 0;
                while i + ticks < chars.len() && chars[i + ticks] == '`' {
                    ticks += 1;
                }
                let content_start = i + ticks;
                let mut j = content_start;
                let mut closed = None;
                while j < chars.len() {
                    if chars[j] == '`' {
                        let mut k = 0;
                        while j + k < chars.len() && chars[j + k] == '`' {
                            k += 1;
                        }
                        if k == ticks {
                            closed = Some((j, j + k));
                            break;
                        }
                        j += k;
                    } else {
                        j += 1;
                    }
                }
                if let Some((end, after)) = closed {
                    let inner: String = chars[content_start..end].iter().collect();
                    out.push_str(inner.trim());
                    i = after;
                } else {
                    for _ in 0..ticks {
                        out.push('`');
                    }
                    i = content_start;
                }
            }
            '!' if i + 1 < chars.len() && chars[i + 1] == '[' => {
                if let Some((label, next)) = parse_md_link(&chars, i + 1) {
                    out.push_str(&strip_inline_markdown(&label));
                    i = next;
                } else {
                    out.push('!');
                    i += 1;
                }
            }
            '[' => {
                if let Some((label, next)) = parse_md_link(&chars, i) {
                    out.push_str(&strip_inline_markdown(&label));
                    i = next;
                } else {
                    out.push('[');
                    i += 1;
                }
            }
            '*' => {
                i += 1;
            }
            '~' if i + 1 < chars.len() && chars[i + 1] == '~' => {
                i += 2;
            }
            '_' => {
                // Only strip `_` emphasis delimiters at word boundaries, keeping `page_url` intact.
                let prev_alnum = i > 0 && chars[i - 1].is_alphanumeric();
                let next_alnum = i + 1 < chars.len() && chars[i + 1].is_alphanumeric();
                if prev_alnum && next_alnum {
                    out.push('_');
                }
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    decode_entities(&out)
}

/// Parses `[label](url)` or `[label][ref]` starting at `chars[start] == '['`.
fn parse_md_link(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut depth = 0usize;
    let mut j = start;
    let mut close_bracket = None;
    while j < chars.len() {
        match chars[j] {
            '\\' if j + 1 < chars.len() => {
                j += 2;
                continue;
            }
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    close_bracket = Some(j);
                    break;
                }
            }
            _ => {}
        }
        j += 1;
    }
    let close = close_bracket?;
    let next = close + 1;
    if next >= chars.len() {
        return None;
    }
    let label: String = chars[start + 1..close].iter().collect();
    if chars[next] == '(' {
        let mut pdepth = 0usize;
        let mut k = next;
        while k < chars.len() {
            match chars[k] {
                '\\' if k + 1 < chars.len() => {
                    k += 2;
                    continue;
                }
                '(' => pdepth += 1,
                ')' => {
                    pdepth -= 1;
                    if pdepth == 0 {
                        return Some((label, k + 1));
                    }
                }
                _ => {}
            }
            k += 1;
        }
        None
    } else if chars[next] == '[' {
        let mut k = next + 1;
        while k < chars.len() && chars[k] != ']' {
            k += 1;
        }
        if k < chars.len() {
            Some((label, k + 1))
        } else {
            None
        }
    } else {
        None
    }
}

/// Computes a GitHub-style heading slug anchor (`My Heading` -> `my-heading`).
fn github_slug(heading: &str) -> String {
    let mut slug = String::with_capacity(heading.len());
    let mut last_dash = true;
    for ch in heading.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                slug.push(lower);
            }
            last_dash = false;
        } else if ch == '_' {
            slug.push('_');
            last_dash = false;
        } else if (ch.is_whitespace() || ch == '-') && !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "section".to_owned()
    } else {
        slug
    }
}

fn unique_slug(base: &str, seen: &mut HashMap<String, usize>) -> String {
    let count = seen.entry(base.to_owned()).or_insert(0);
    let result = if *count == 0 { base.to_owned() } else { format!("{base}-{}", *count) };
    *count += 1;
    result
}

// ---------------------------------------------------------------------------
// Finalizing documents per page
// ---------------------------------------------------------------------------

fn finalize_sections(
    page_url: &str,
    page_title: &str,
    meta_description: &str,
    mut drafts: Vec<SectionDraft>,
    split_sections: bool,
) -> Vec<SiteDoc> {
    if !meta_description.is_empty() {
        if let Some(root) = drafts.first_mut() {
            let clean_root = collapse_ws(&root.body);
            if !clean_root.contains(meta_description) {
                if clean_root.is_empty() {
                    meta_description.clone_into(&mut root.body);
                } else {
                    root.body = format!("{meta_description} {clean_root}");
                }
            }
        }
    }

    let has_named_sections = split_sections && drafts.iter().skip(1).any(|d| d.anchor.is_some());
    let mut seen_anchors: HashMap<String, usize> = HashMap::new();
    let mut docs = Vec::with_capacity(drafts.len());

    for (idx, draft) in drafts.into_iter().enumerate() {
        let body = collapse_ws(&draft.body);
        let code = clean_code(&draft.code);
        let section = collapse_ws(&draft.section);

        // Skip an empty root intro when the page starts straight with a split heading.
        if idx == 0 && has_named_sections && body.is_empty() && code.is_empty() {
            continue;
        }
        // Skip empty trailing/duplicate sections that have no heading and no content.
        if idx > 0 && draft.is_empty() && section.is_empty() {
            continue;
        }

        let url = match draft.anchor {
            Some(anchor) => {
                let unique = unique_slug(&anchor, &mut seen_anchors);
                format!("{page_url}#{unique}")
            }
            None => page_url.to_owned(),
        };

        docs.push(SiteDoc {
            id: url.clone(),
            title: page_title.to_owned(),
            section,
            code,
            body,
            url,
            page_url: page_url.to_owned(),
        });
    }

    // Ensure every page yields at least one document when it has a title.
    if docs.is_empty() && !page_title.is_empty() {
        docs.push(SiteDoc {
            id: page_url.to_owned(),
            title: page_title.to_owned(),
            section: String::new(),
            code: String::new(),
            body: meta_description.to_owned(),
            url: page_url.to_owned(),
            page_url: page_url.to_owned(),
        });
    }

    docs
}

// ---------------------------------------------------------------------------
// Output: TalonSearch index and NDJSON
// ---------------------------------------------------------------------------

fn write_index(
    out_dir: &Path,
    docs: &[SiteDoc],
    language: StemmerMode,
    force: bool,
) -> io::Result<()> {
    let out: PathBuf = out_dir.components().collect();
    match fs::symlink_metadata(&out) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(fail(format!(
                "{} is a symbolic link; pass a real directory",
                out.display()
            )));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(fail(format!("{} already exists and is not a directory", out.display())));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let existing_non_empty = out.exists() && !names_in(&out)?.is_empty();
    if existing_non_empty && !force {
        return Err(fail(format!(
            "{} already exists and is not empty; use --force to replace it",
            out.display()
        )));
    }
    if existing_non_empty {
        refuse_foreign(&out)?;
    }

    let schema = site_schema(language);

    // If `out` has no parent/file_name (e.g. `.`), write directly into it when empty.
    let Some(name) = out.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        if existing_non_empty {
            return Err(fail(format!(
                "cannot atomically replace {}; pass a named output directory",
                out.display()
            )));
        }
        return build_index_at(&out, docs, schema);
    };

    let parent = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;

    let staging = create_temp_dir_beside(parent, &format!(".{name}.site-staging"))?;
    let built = build_index_at(&staging, docs, schema);
    if let Err(e) = built {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }

    if existing_non_empty {
        let writer_lock =
            talonsearch_core::freeze::lock_out_writers(&out).map_err(|e| in_use(&out, e))?;
        // Windows does not rename a directory while a file inside it is open.
        let writer_lock = cfg!(unix).then_some(writer_lock);
        let prev = reserve_sibling_path(parent, &format!(".{name}.site-prev"));
        if let Err(e) = fs::rename(&out, &prev) {
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }
        if let Err(e) = fs::rename(&staging, &out) {
            let _ = fs::rename(&prev, &out);
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }
        let _ = talonsearch_core::sync_dir(parent);
        drop(writer_lock);
        if let Err(e) = talonsearch_core::delete_index(&prev) {
            talonsearch_core::log!(
                "talonsearch: could not delete replaced index in {}: {e}",
                prev.display()
            );
        }
    } else {
        if out.exists() {
            // Remove empty target directory so `rename` succeeds on all platforms.
            fs::remove_dir(&out).inspect_err(|_| {
                let _ = fs::remove_dir_all(&staging);
            })?;
        }
        fs::rename(&staging, &out).inspect_err(|_| {
            let _ = fs::remove_dir_all(&staging);
        })?;
        let _ = talonsearch_core::sync_dir(parent);
    }

    Ok(())
}

fn build_index_at(dir: &Path, docs: &[SiteDoc], schema: IndexSchema) -> io::Result<()> {
    let eng = TalonEngine::create_empty(dir, schema)?;
    for chunk in docs.chunks(INDEX_BATCH_SIZE) {
        let mut batch = Vec::with_capacity(chunk.len());
        for doc in chunk {
            let mut map = Map::with_capacity(7);
            map.insert("id".to_owned(), Value::String(doc.id.clone()));
            map.insert("title".to_owned(), Value::String(doc.title.clone()));
            map.insert("section".to_owned(), Value::String(doc.section.clone()));
            map.insert("code".to_owned(), Value::String(doc.code.clone()));
            map.insert("body".to_owned(), Value::String(doc.body.clone()));
            map.insert("url".to_owned(), Value::String(doc.url.clone()));
            map.insert("page_url".to_owned(), Value::String(doc.page_url.clone()));
            let mapped = eng
                .mapper()
                .read_doc(&map)
                .map_err(|e| fail(format!("document {}: {e}", doc.id)))?;
            batch.push(mapped);
        }
        eng.upsert_batch_live(batch)?;
    }
    eng.compact(1)?;
    Ok(())
}

fn create_temp_dir_beside(parent: &Path, prefix: &str) -> io::Result<PathBuf> {
    let pid = std::process::id();
    let mut n = 0usize;
    loop {
        let candidate = parent.join(format!("{prefix}.{pid}-{n}"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e),
        }
    }
}

fn reserve_sibling_path(parent: &Path, prefix: &str) -> PathBuf {
    let pid = std::process::id();
    let mut n = 0usize;
    loop {
        let candidate = parent.join(format!("{prefix}.{pid}-{n}"));
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

fn write_ndjson(target: &str, docs: &[SiteDoc], force: bool) -> io::Result<()> {
    if target == "-" {
        let mut out = io::BufWriter::new(io::stdout().lock());
        for doc in docs {
            serde_json::to_writer(&mut out, doc).map_err(io::Error::other)?;
            writeln!(out)?;
        }
        out.flush()?;
        return Ok(());
    }

    let path = Path::new(target);
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if !force {
                return Err(fail(format!("{target} already exists; use --force to replace it")));
            }
        }
        Ok(meta) if !meta.is_file() => {
            return Err(fail(format!("{target} is not a file")));
        }
        Ok(_) if !force => {
            return Err(fail(format!("{target} already exists; use --force to replace it")));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();
    let pid = std::process::id();
    let mut n = 0usize;
    let (part, file) = loop {
        let candidate = parent.join(format!(".{file_name}.{pid}-{n}.part"));
        match private().create_new(true).open(&candidate) {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e),
        }
    };

    let write_res = (|| -> io::Result<()> {
        let mut writer = io::BufWriter::new(file);
        for doc in docs {
            serde_json::to_writer(&mut writer, doc).map_err(io::Error::other)?;
            writeln!(writer)?;
        }
        writer.flush()?;
        writer.into_inner().map_err(io::IntoInnerError::into_error)?.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&part);
        return Err(e);
    }

    if let Err(e) = fs::rename(&part, path) {
        let _ = fs::remove_file(&part);
        return Err(e);
    }
    let _ = talonsearch_core::sync_dir(parent);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use talonsearch_core::ParsedSearchRequest;

    fn temp_dir(label: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("talon_site_{label}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn computes_clean_urls_with_and_without_base_url() {
        assert_eq!(build_page_url("index.html", FileKind::Html, None), "/");
        assert_eq!(
            build_page_url("guide/install/index.html", FileKind::Html, None),
            "/guide/install/"
        );
        assert_eq!(build_page_url("guide/foo.html", FileKind::Html, None), "/guide/foo.html");
        assert_eq!(build_page_url("index.md", FileKind::Markdown, None), "/");
        assert_eq!(build_page_url("guide/index.md", FileKind::Markdown, None), "/guide/");
        assert_eq!(build_page_url("guide/intro.md", FileKind::Markdown, None), "/guide/intro");

        assert_eq!(build_page_url("index.html", FileKind::Html, Some("/docs")), "/docs/");
        assert_eq!(build_page_url("index.html", FileKind::Html, Some("/docs/")), "/docs/");
        assert_eq!(
            build_page_url("guide/install/index.html", FileKind::Html, Some("/docs")),
            "/docs/guide/install/"
        );
        assert_eq!(
            build_page_url("guide/foo.html", FileKind::Html, Some("docs")),
            "/docs/guide/foo.html"
        );
        assert_eq!(
            build_page_url("guide/foo.html", FileKind::Html, Some("https://example.com/docs/")),
            "https://example.com/docs/guide/foo.html"
        );
    }

    #[test]
    fn decodes_html_entities_and_preserves_unknown_ones() {
        assert_eq!(
            decode_entities("A &amp; B &lt;tag&gt; &quot;hi&quot; &#39;ok&#39; a&nbsp;b"),
            "A & B <tag> \"hi\" 'ok' a b"
        );
        assert_eq!(decode_entities("it&#8217;s &#x2014; &#X2605;"), "it\u{2019}s \u{2014} ★");
        assert_eq!(decode_entities("AT&T &unknown; &"), "AT&T &unknown; &");
    }

    #[test]
    fn extracts_html_sections_code_entities_and_skips_ignored_elements() {
        let html = r#"<!doctype html>
<html>
<head>
  <title>Install &amp; Setup</title>
  <meta name="description" content="Quickstart guide for static sites.">
  <style>.hidden { display: none; }</style>
</head>
<body>
  <nav><a href="/">Home</a><a href="/blog">Blog</a></nav>
  <main>
    <h1>Install &amp; Setup</h1>
    <p>Welcome to <strong>TalonSearch</strong>&nbsp;&mdash; fast search.</p>
    <div data-talonsearch-ignore>
      <div>nested ignored banner</div>
      <h2 id="ignored-heading">Should Not Appear</h2>
    </div>
    <aside data-pagefind-ignore="all">Pagefind ignored sidebar</aside>
    <svg><text>SVG Noise</text></svg>
    <noscript>Enable JS</noscript>
    <template><p>Template noise</p></template>
    <script>const secret = "do_not_index"; if (a < b) {}</script>

    <h2 id="setup">Setup with <code>cargo</code></h2>
    <p>Run the installer &amp; check version.</p>
    <pre><code>talonsearch index-site ./public --out ./idx</code></pre>

    <h3>Unanchored Subheading</h3>
    <p>Stays inside the setup section.</p>

    <h3 id="verify">Verify &amp; Test</h3>
    <p>Query <code>url</code> and <code>page_url</code> filters.</p>
  </main>
  <footer>Copyright 2026</footer>
</body>
</html>"#;

        let docs = extract_html(html, "/guide/", "index", true);
        assert_eq!(docs.len(), 3, "expected root + 2 anchored sections: {docs:#?}");

        assert_eq!(docs[0].id, "/guide/");
        assert_eq!(docs[0].url, "/guide/");
        assert_eq!(docs[0].page_url, "/guide/");
        assert_eq!(docs[0].title, "Install & Setup");
        assert_eq!(docs[0].section, "");
        assert!(docs[0].body.contains("Quickstart guide for static sites."));
        assert!(docs[0].body.contains("Welcome to TalonSearch"));
        for noise in [
            "Home",
            "Blog",
            "Copyright",
            "nested ignored banner",
            "Should Not Appear",
            "Pagefind ignored sidebar",
            "SVG Noise",
            "Enable JS",
            "Template noise",
            "do_not_index",
            ".hidden",
        ] {
            assert!(
                !docs[0].body.contains(noise) && !docs[0].code.contains(noise),
                "leaked {noise:?} into root doc: {:?}",
                docs[0]
            );
        }

        assert_eq!(docs[1].id, "/guide/#setup");
        assert_eq!(docs[1].url, "/guide/#setup");
        assert_eq!(docs[1].page_url, "/guide/");
        assert_eq!(docs[1].title, "Install & Setup");
        assert_eq!(docs[1].section, "Setup with cargo");
        assert!(docs[1].body.contains("Run the installer & check version."));
        assert!(docs[1].body.contains("Unanchored Subheading"));
        assert!(docs[1].body.contains("Stays inside the setup section."));
        assert_eq!(docs[1].code, "talonsearch index-site ./public --out ./idx");

        assert_eq!(docs[2].id, "/guide/#verify");
        assert_eq!(docs[2].section, "Verify & Test");
        assert_eq!(docs[2].code, "url\npage_url");
        assert_eq!(docs[2].body, "Query and filters.");
    }

    #[test]
    fn extracts_markdown_frontmatter_sections_and_fenced_code() {
        let md = r#"---
title: "Static Site Guide"
description: Build indexes without a custom crawler
nested:
  title: Ignore Nested Title
---

Intro paragraph with [a link](https://example.com) and `page_url` inline code.

## Getting Started

Install with **one** command:

```bash
# This comment must not split sections
talonsearch index-site ./dist --out ./idx
```

### Checking Results

Run a search using `talonsearch search` or _browser_ mode.

## Getting Started

Second section with duplicate heading gets a unique slug.
"#;

        let docs = extract_markdown(md, "/docs/guide", "guide", true);
        assert_eq!(docs.len(), 4, "{docs:#?}");

        assert_eq!(docs[0].id, "/docs/guide");
        assert_eq!(docs[0].title, "Static Site Guide");
        assert_eq!(docs[0].section, "");
        assert!(docs[0].body.contains("Build indexes without a custom crawler"));
        assert!(docs[0].body.contains("Intro paragraph with a link and page_url inline code."));

        assert_eq!(docs[1].id, "/docs/guide#getting-started");
        assert_eq!(docs[1].section, "Getting Started");
        assert_eq!(docs[1].body, "Install with one command:");
        assert!(docs[1].code.contains("# This comment must not split sections"));
        assert!(docs[1].code.contains("talonsearch index-site ./dist --out ./idx"));

        assert_eq!(docs[2].id, "/docs/guide#checking-results");
        assert_eq!(docs[2].section, "Checking Results");
        assert_eq!(docs[2].body, "Run a search using talonsearch search or browser mode.");

        assert_eq!(docs[3].id, "/docs/guide#getting-started-1");
        assert_eq!(docs[3].section, "Getting Started");
        assert_eq!(docs[3].body, "Second section with duplicate heading gets a unique slug.");
    }

    #[test]
    fn malformed_html_does_not_panic_or_hang() {
        let nasty = format!(
            "<!-- unclosed comment {} <a href=\"unclosed <script>var x = 1; <h2 id='a'>Title",
            "<div ".repeat(500)
        );
        let docs = extract_html(&nasty, "/broken.html", "broken", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].title, "broken");
    }

    #[test]
    fn excludes_prefixes_and_globs_without_false_prefix_matches() {
        let site = temp_dir("excludes");
        fs::create_dir_all(site.join("assets")).unwrap();
        fs::create_dir_all(site.join("assets-guide")).unwrap();
        fs::create_dir_all(site.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(site.join(".git")).unwrap();
        fs::create_dir_all(site.join("drafts")).unwrap();

        fs::write(site.join("index.html"), "<title>Home</title><p>Hello</p>").unwrap();
        fs::write(site.join("404.html"), "<title>Not Found</title><p>Missing</p>").unwrap();
        fs::write(site.join("assets/widget.html"), "<title>Asset</title>").unwrap();
        fs::write(site.join("assets-guide/index.html"), "<title>Assets Guide</title><p>Keep</p>")
            .unwrap();
        fs::write(site.join("node_modules/pkg/index.html"), "<title>Dep</title>").unwrap();
        fs::write(site.join(".git/info.html"), "<title>Git</title>").unwrap();
        fs::write(site.join(".hidden.html"), "<title>Hidden</title>").unwrap();
        fs::write(site.join("drafts/post.draft.md"), "# Draft Post").unwrap();
        fs::write(site.join("notes.txt"), "plain text ignored").unwrap();

        let excludes = vec!["/assets".to_owned(), "/404.html".to_owned(), "*.draft.md".to_owned()];
        let extracted = collect_site_docs(&site, None, &excludes, true, MAX_FILE_BYTES).unwrap();
        let urls: Vec<&str> = extracted.docs.iter().map(|d| d.url.as_str()).collect();
        assert_eq!(urls, vec!["/assets-guide/", "/"]);

        let _ = fs::remove_dir_all(&site);
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlinks_including_cycles_and_outside_targets() {
        use std::os::unix::fs::symlink;

        let site = temp_dir("symlinks");
        let outside = temp_dir("outside");
        fs::write(outside.join("secret.html"), "<title>Secret</title><p>Outside</p>").unwrap();
        fs::write(site.join("index.html"), "<title>Root</title><p>Inside</p>").unwrap();

        symlink(&site, site.join("loop")).unwrap();
        symlink(&outside, site.join("escape")).unwrap();
        symlink(outside.join("secret.html"), site.join("linked.html")).unwrap();

        let extracted = collect_site_docs(&site, None, &[], true, MAX_FILE_BYTES).unwrap();
        assert_eq!(extracted.pages, 1);
        assert_eq!(extracted.docs.len(), 1);
        assert_eq!(extracted.docs[0].title, "Root");

        let _ = fs::remove_dir_all(&site);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn skips_oversized_files_cleanly_and_uses_h1_and_article_fallbacks() {
        let site = temp_dir("cap_and_fallback");
        fs::write(
            site.join("small.html"),
            "<body><header>Header</header><article><h1>Article Title</h1><p>Body text</p></article></body>",
        )
        .unwrap();
        fs::write(site.join("huge.html"), format!("<p>{}</p>", "x".repeat(512))).unwrap();

        let extracted = collect_site_docs(&site, None, &[], true, 256).unwrap();
        assert_eq!(extracted.pages, 1);
        assert_eq!(extracted.skipped_large, 1);
        assert_eq!(extracted.docs.len(), 1);
        assert_eq!(extracted.docs[0].title, "Article Title");
        assert!(extracted.docs[0].body.contains("Body text"));
        assert!(!extracted.docs[0].body.contains("Header"));

        let _ = fs::remove_dir_all(&site);
    }

    #[test]
    fn indexes_html_and_markdown_site_and_searches_with_talon_engine() {
        let root = temp_dir("e2e");
        let site = root.join("site");
        let out = root.join("index");
        let ndjson = root.join("docs.ndjson");

        fs::create_dir_all(site.join("guide")).unwrap();
        fs::create_dir_all(site.join("blog")).unwrap();

        fs::write(
            site.join("index.html"),
            r"<!doctype html>
<html>
<head><title>TalonSearch Docs</title></head>
<body>
  <nav>Navigation Links</nav>
  <main>
    <h1>TalonSearch Docs</h1>
    <p>Embedded full-text search engine.</p>
  </main>
</body>
</html>",
        )
        .unwrap();

        fs::write(
            site.join("guide/index.html"),
            r#"<!doctype html>
<html>
<head><title>Installation Guide</title></head>
<body>
  <nav>SidebarNavPayload</nav>
  <script>console.log("secretscriptpayload")</script>
  <main>
    <p>How to install &amp; run TalonSearch.</p>
    <div data-talonsearch-ignore>IgnoredWidgetPayload</div>
    <h2 id="setup">Quick Setup</h2>
    <p>Build your static index in one step.</p>
    <pre><code>talonsearch_index_site_cmd --out ./site-idx</code></pre>
  </main>
</body>
</html>"#,
        )
        .unwrap();

        fs::write(
            site.join("blog/release.md"),
            r#"---
title: Release Notes
---

We shipped static site indexing.

## Browser Support

Use WebAssembly for offline docs search.

```ts
const idx = await TalonBrowserIndex.openOrCreate("docs", { schema });
```
"#,
        )
        .unwrap();

        let opts = SiteOptions {
            site_dir: site.clone(),
            out_dir: Some(out.clone()),
            base_url: Some("/docs".to_owned()),
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            force: false,
            ndjson: Some(ndjson.display().to_string()),
            json: false,
        };
        let summary = run(&opts).unwrap().unwrap();
        assert_eq!(summary.pages, 3);
        assert_eq!(summary.documents, 5);

        // Verify NDJSON file has 5 lines of valid JSON.
        let ndjson_text = fs::read_to_string(&ndjson).unwrap();
        assert_eq!(ndjson_text.lines().count(), 5);

        // Open the built index with TalonEngine and run real searches!
        let eng = TalonEngine::open(&out).unwrap();
        let search = |q: &str, page_filter: Option<&str>| {
            let mut req = ParsedSearchRequest {
                query: q.to_owned(),
                limit: 10,
                include_docs: true,
                ..ParsedSearchRequest::default()
            };
            if let Some(page) = page_filter {
                req.filter =
                    eng.mapper().read_filter(serde_json::json!({ "page_url": page })).unwrap();
            }
            let built = req.into_search_request(eng.mapper()).unwrap();
            eng.search(&built).unwrap()
        };

        // Title search
        let res = search("Installation", None);
        assert!(!res.hits.is_empty(), "expected title hit for Installation");
        assert!(res.hits.iter().all(|h| h.doc.as_ref().unwrap().key.starts_with("/docs/guide/")));

        // Section heading search
        let res = search("Quick Setup", None);
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].doc.as_ref().unwrap().key, "/docs/guide/#setup");

        // Code field search (HTML <pre><code> and Markdown fenced block)
        let res = search("\"talonsearch_index_site_cmd\"", None);
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].doc.as_ref().unwrap().key, "/docs/guide/#setup");

        let res = search("TalonBrowserIndex", None);
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].doc.as_ref().unwrap().key, "/docs/blog/release#browser-support");

        // Body search
        let res = search("WebAssembly", None);
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].doc.as_ref().unwrap().key, "/docs/blog/release#browser-support");

        // Ignored / script content must not be indexed
        assert!(search("secretscriptpayload", None).hits.is_empty());
        assert!(search("IgnoredWidgetPayload", None).hits.is_empty());
        assert!(search("SidebarNavPayload", None).hits.is_empty());

        // Filter by `page_url`
        let res = search("static", Some("/docs/blog/release"));
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits[0].doc.as_ref().unwrap().key, "/docs/blog/release");

        drop(eng);

        // Re-running without --force refuses to overwrite existing index.
        assert!(run(&opts).is_err());

        // Re-running with --force and --no-sections atomically replaces the index.
        let opts_no_sections =
            SiteOptions { sections: false, force: true, ndjson: None, ..opts.clone() };
        let summary2 = run(&opts_no_sections).unwrap().unwrap();
        assert_eq!(summary2.pages, 3);
        assert_eq!(summary2.documents, 3);

        let eng2 = TalonEngine::open(&out).unwrap();
        assert_eq!(eng2.sizes().documents, 3);
        drop(eng2);

        // Refuses to wipe a foreign non-index directory even with --force.
        let foreign = root.join("foreign");
        fs::create_dir_all(&foreign).unwrap();
        fs::write(foreign.join("important.txt"), "do not delete").unwrap();
        let bad_opts =
            SiteOptions { out_dir: Some(foreign.clone()), force: true, ndjson: None, ..opts };
        assert!(run(&bad_opts).is_err());
        assert!(foreign.join("important.txt").exists());

        let _ = fs::remove_dir_all(&root);
    }
}

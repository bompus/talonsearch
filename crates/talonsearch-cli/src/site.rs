//! `talonsearch index-site`: extract static HTML and Markdown pages into a new TalonSearch index
//! (or JSON / NDJSON) without external dependencies.

use crate::backup::private;
use crate::config::fail;
use serde::{Serialize, Serializer};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::ops::Deref;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use talonsearch_core::mapping::{xxh64, MAX_KEY_BYTES};
use talonsearch_core::{FieldList, IndexSchema, StemmerMode, TalonEngine};

/// Maximum bytes read from any single HTML or Markdown file (16 MiB).
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum byte length kept for a page title or section heading.
const MAX_TITLE_BYTES: usize = 4 * 1024;
/// Number of documents buffered before flushing a batch to the engine.
const INDEX_BATCH_DOCS: usize = 5_000;
/// Approximate text bytes buffered before flushing a batch to the engine (16 MiB).
const INDEX_BATCH_BYTES: usize = 16 * 1024 * 1024;

/// Cheaply cloneable string shared across sections of the same page (such as `title` and `page_url`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SharedStr(Arc<str>);

impl SharedStr {
    fn new(s: &str) -> Self {
        Self(Arc::from(s))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl Deref for SharedStr {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl PartialEq<&str> for SharedStr {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl Serialize for SharedStr {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

/// Options for `talonsearch index-site`.
#[derive(Debug, Clone)]
pub(crate) struct SiteOptions {
    pub site_dir: PathBuf,
    pub out_dir: Option<PathBuf>,
    pub base_url: Option<String>,
    pub exclude: Vec<String>,
    pub language: StemmerMode,
    pub sections: bool,
    pub ndjson: Option<String>,
    pub json: bool,
}

/// One extracted page or section document matching [`site_schema`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SiteDoc {
    pub id: String,
    pub title: SharedStr,
    pub section: String,
    pub code: String,
    pub body: String,
    pub url: String,
    pub page_url: SharedStr,
}

impl SiteDoc {
    fn text_bytes(&self) -> usize {
        self.id.len()
            + self.title.len()
            + self.section.len()
            + self.code.len()
            + self.body.len()
            + self.url.len()
            + self.page_url.len()
    }
}

/// Counters produced while walking and extracting a site directory.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct WalkStats {
    pub pages: usize,
    pub documents: usize,
    pub skipped_large: usize,
}

/// Result of collecting all site documents into memory (primarily for tests).
#[cfg(test)]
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

/// Runs `talonsearch index-site`, validating all destinations before writing and streaming
/// extracted documents directly into the new output index and/or JSON/NDJSON stream.
pub(crate) fn run(opts: &SiteOptions) -> io::Result<Option<SiteSummary>> {
    let began = Instant::now();
    let site_root = validate_site_dir(&opts.site_dir)?;

    let norm_out = opts.out_dir.as_deref().map(normalize_target_path);
    let norm_ndjson = opts.ndjson.as_deref().map(|t| {
        if t == "-" {
            PathBuf::from("-")
        } else {
            normalize_target_path(Path::new(t))
        }
    });

    // Validate both `--out` and `--ndjson` destinations before creating or writing either.
    validate_output_destinations(norm_out.as_deref(), norm_ndjson.as_deref())?;

    if opts.json {
        let mut out = io::BufWriter::new(io::stdout().lock());
        writeln!(out, "[")?;
        let mut first = true;
        let stats = stream_site_docs(
            &site_root,
            opts.base_url.as_deref(),
            &opts.exclude,
            opts.sections,
            MAX_FILE_BYTES,
            |doc| {
                if !first {
                    writeln!(out, ",")?;
                }
                first = false;
                serde_json::to_writer_pretty(&mut out, &doc).map_err(io::Error::other)?;
                Ok(())
            },
        )?;
        if !first {
            writeln!(out)?;
        }
        writeln!(out, "]")?;
        out.flush()?;
        let ms = began.elapsed().as_millis();
        let unit = if opts.sections { "sections" } else { "documents" };
        talonsearch_core::log!(
            "talonsearch: extracted {} pages ({} {unit}) in {ms}ms",
            stats.pages,
            stats.documents
        );
        return Ok(None);
    }

    let ndjson_to_stdout = opts.ndjson.as_deref() == Some("-");
    let mut index_writer = match &norm_out {
        Some(out_dir) => Some(FreshIndex::create(out_dir, opts.language)?),
        None => None,
    };
    let mut ndjson_writer = match &norm_ndjson {
        Some(target) => match StagedNdjson::prepare(target) {
            Ok(w) => Some(w),
            Err(e) => {
                if let Some(idx) = index_writer {
                    idx.abort();
                }
                return Err(e);
            }
        },
        None => None,
    };

    let stream_res = stream_site_docs(
        &site_root,
        opts.base_url.as_deref(),
        &opts.exclude,
        opts.sections,
        MAX_FILE_BYTES,
        |doc| {
            if let Some(writer) = ndjson_writer.as_mut() {
                writer.write_doc(&doc)?;
            }
            if let Some(index) = index_writer.as_mut() {
                index.push_doc(&doc)?;
            }
            Ok(())
        },
    );

    let stats = match stream_res {
        Ok(stats) => stats,
        Err(e) => {
            if let Some(w) = ndjson_writer {
                w.abort();
            }
            if let Some(idx) = index_writer {
                idx.abort();
            }
            return Err(e);
        }
    };

    // Finalize the index first so a compaction failure never publishes a partial NDJSON file.
    if let Some(idx) = index_writer {
        if let Err(e) = idx.commit() {
            if let Some(w) = ndjson_writer {
                w.abort();
            }
            return Err(e);
        }
    }
    if let Some(w) = ndjson_writer {
        w.commit()?;
    }

    let elapsed_ms = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX);
    let unit = if opts.sections { "sections" } else { "documents" };
    if let Some(out_dir) = &opts.out_dir {
        talonsearch_core::log!(
            "talonsearch: indexed {} pages ({} {unit}) into {} in {elapsed_ms}ms",
            stats.pages,
            stats.documents,
            out_dir.display()
        );
    } else if let Some(ndjson_path) = &opts.ndjson {
        talonsearch_core::log!(
            "talonsearch: wrote {} pages ({} {unit}) to {ndjson_path} in {elapsed_ms}ms",
            stats.pages,
            stats.documents
        );
    }

    if ndjson_to_stdout {
        return Ok(None);
    }

    Ok(Some(SiteSummary {
        out: opts.out_dir.as_ref().map(|p| p.display().to_string()),
        ndjson: opts.ndjson.clone(),
        pages: stats.pages,
        documents: stats.documents,
        skipped_large: stats.skipped_large,
        language: opts.language,
        sections: opts.sections,
        elapsed_ms,
    }))
}

/// Normalizes trailing path separators and non-leading `.` components (so `dist/`, `dist/.`,
/// and `dist/./` all collapse to `dist`) before calling `fs::symlink_metadata` or using the path.
fn normalize_target_path(path: &Path) -> PathBuf {
    path.components().collect()
}

/// Validates `<site-dir>` without following a symlink at the root itself (including `link/`,
/// `link/.`, and `link/./`).
fn validate_site_dir(site_dir: &Path) -> io::Result<PathBuf> {
    let normalized = normalize_target_path(site_dir);
    let meta = fs::symlink_metadata(&normalized)
        .map_err(|e| fail(format!("cannot read site directory {}: {e}", site_dir.display())))?;
    if meta.file_type().is_symlink() {
        return Err(fail(format!(
            "{} is a symbolic link; pass a real directory",
            site_dir.display()
        )));
    }
    if !meta.is_dir() {
        return Err(fail(format!("{} is not a directory", site_dir.display())));
    }
    Ok(normalized)
}

/// Collects all extracted documents into a `Vec` (convenience helper for tests).
#[cfg(test)]
pub(crate) fn collect_site_docs(
    site_dir: &Path,
    base_url: Option<&str>,
    excludes: &[String],
    sections: bool,
    max_file_bytes: u64,
) -> io::Result<ExtractedSite> {
    let root = validate_site_dir(site_dir)?;
    let mut docs = Vec::new();
    let stats = stream_site_docs(&root, base_url, excludes, sections, max_file_bytes, |doc| {
        docs.push(doc);
        Ok(())
    })?;
    Ok(ExtractedSite { pages: stats.pages, skipped_large: stats.skipped_large, docs })
}

/// Walks `site_dir` deterministically and streams every extracted document to `on_doc`.
fn stream_site_docs(
    site_dir: &Path,
    base_url: Option<&str>,
    excludes: &[String],
    sections: bool,
    max_file_bytes: u64,
    mut on_doc: impl FnMut(SiteDoc) -> io::Result<()>,
) -> io::Result<WalkStats> {
    let rules: Vec<ExcludeRule> = excludes.iter().filter_map(|p| ExcludeRule::parse(p)).collect();
    let mut files: Vec<(String, PathBuf, FileKind)> = Vec::new();
    walk_dir(site_dir, "", &rules, &mut files)?;

    let mut stats = WalkStats::default();
    let mut seen_ids: HashMap<String, usize> = HashMap::new();

    for (rel_path, abs_path, kind) in files {
        let Some(text) = read_file_capped(&abs_path, &rel_path, max_file_bytes)? else {
            stats.skipped_large += 1;
            continue;
        };
        stats.pages += 1;
        let page_url = build_page_url(&rel_path, kind, base_url);
        let stem = fallback_title_from_rel(&rel_path);
        let extracted = match kind {
            FileKind::Html => extract_html(&text, &page_url, &stem, sections),
            FileKind::Markdown => extract_markdown(&text, &page_url, &stem, sections),
        };
        for mut doc in extracted {
            if let Some(prev_count) = seen_ids.get(&doc.id).copied() {
                let base_id = doc.id.clone();
                let mut suffix = prev_count;
                let mut candidate = bounded_doc_id(&format!("{base_id}-{suffix}"));
                while seen_ids.contains_key(&candidate) {
                    suffix += 1;
                    candidate = bounded_doc_id(&format!("{base_id}-{suffix}"));
                }
                seen_ids.insert(base_id, suffix + 1);
                seen_ids.insert(candidate.clone(), 1);
                doc.id = candidate;
            } else {
                seen_ids.insert(doc.id.clone(), 1);
            }
            stats.documents += 1;
            on_doc(doc)?;
        }
    }

    Ok(stats)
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
            Self::PathGlob(pattern) => path_glob_match(pattern, rel_with_slash),
            Self::NameGlob(pattern) => segment_glob_match(pattern, file_name),
        }
    }
}

/// Segment-aware path glob matcher supporting `**` (zero or more whole path segments, retaining
/// full backtracking across nested paths), `*` (within one segment), and `?` (one non-`/` char).
fn path_glob_match(pattern: &str, path: &str) -> bool {
    let p_segs: Vec<&str> =
        pattern.trim_start_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let t_segs: Vec<&str> =
        path.trim_start_matches('/').split('/').filter(|s| !s.is_empty()).collect();

    // If any pattern segment mixes `**` with other characters (e.g. `foo**bar`), use char-level DP.
    if p_segs.iter().any(|seg| *seg != "**" && seg.contains("**")) {
        return char_glob_match(pattern, path);
    }

    let m = t_segs.len();
    let mut dp = vec![false; m + 1];
    dp[0] = true;

    for p_seg in &p_segs {
        let mut next = vec![false; m + 1];
        if *p_seg == "**" {
            // `**` matches 0 or more whole path segments.
            let mut seen = false;
            for ti in 0..=m {
                seen |= dp[ti];
                next[ti] = seen;
            }
        } else {
            for ti in 0..m {
                if dp[ti] && segment_glob_match(p_seg, t_segs[ti]) {
                    next[ti + 1] = true;
                }
            }
        }
        dp = next;
    }
    dp[m]
}

/// Linear-time single-segment wildcard matcher (`*` and `?`, no `/` semantics).
fn segment_glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            while pi < p.len() && p[pi] == '*' {
                pi += 1;
            }
            star_pi = Some(pi);
            star_ti = ti;
        } else if pi < p.len() && (p[pi] == t[ti] || p[pi] == '?') {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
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

/// Character-level DP fallback for patterns with `**` inside a path segment (e.g. `/a**.md`).
fn char_glob_match(pattern: &str, text: &str) -> bool {
    #[derive(Clone, Copy)]
    enum Tok {
        DoubleStar,
        Star,
        Any,
        Lit(char),
    }
    let raw: Vec<char> = pattern.chars().collect();
    let mut toks = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == '*' {
            let mut stars = 0;
            while i < raw.len() && raw[i] == '*' {
                stars += 1;
                i += 1;
            }
            toks.push(if stars >= 2 { Tok::DoubleStar } else { Tok::Star });
        } else if raw[i] == '?' {
            toks.push(Tok::Any);
            i += 1;
        } else {
            toks.push(Tok::Lit(raw[i]));
            i += 1;
        }
    }

    let t: Vec<char> = text.chars().collect();
    let m = t.len();
    let mut dp = vec![false; m + 1];
    dp[0] = true;

    for tok in toks {
        let mut next = vec![false; m + 1];
        match tok {
            Tok::DoubleStar => {
                let mut seen = false;
                for ti in 0..=m {
                    seen |= dp[ti];
                    next[ti] = seen;
                }
            }
            Tok::Star => {
                let mut seen = false;
                for ti in 0..=m {
                    if ti > 0 && t[ti - 1] == '/' {
                        seen = false;
                    }
                    seen |= dp[ti];
                    next[ti] = seen;
                }
            }
            Tok::Any => {
                for ti in 0..m {
                    if dp[ti] && t[ti] != '/' {
                        next[ti + 1] = true;
                    }
                }
            }
            Tok::Lit(c) => {
                for ti in 0..m {
                    if dp[ti] && t[ti] == c {
                        next[ti + 1] = true;
                    }
                }
            }
        }
        dp = next;
    }
    dp[m]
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
    let file = File::open(path)?;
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

/// Percent-encodes one URL path segment or fragment identifier per RFC 3986 (leaving unreserved
/// ASCII `A-Za-z0-9-._~` verbatim and encoding `#`, `%`, `?`, spaces, and non-ASCII bytes).
fn percent_encode_component(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[(b >> 4) as usize]));
            out.push(char::from(HEX[(b & 0x0f) as usize]));
        }
    }
    out
}

/// Percent-encodes each `/`-separated segment of a relative path while preserving `/` separators.
fn encode_rel_segments(rel: &str) -> String {
    rel.split('/').map(percent_encode_component).collect::<Vec<_>>().join("/")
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
                format!("/{}/", encode_rel_segments(dir))
            } else {
                format!("/{}", encode_rel_segments(rel_path))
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
                format!("/{}/", encode_rel_segments(dir))
            } else if let Some(stem) = strip_suffix_ascii_case(rel_path, ".md")
                .or_else(|| strip_suffix_ascii_case(rel_path, ".markdown"))
            {
                format!("/{}", encode_rel_segments(stem))
            } else {
                format!("/{}", encode_rel_segments(rel_path))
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

/// UTF-8 safe case-insensitive ASCII suffix stripper.
fn strip_suffix_ascii_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let prefix_len = s.len().checked_sub(suffix.len())?;
    if s.is_char_boundary(prefix_len)
        && s.as_bytes()[prefix_len..].eq_ignore_ascii_case(suffix.as_bytes())
    {
        Some(&s[..prefix_len])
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

fn truncate_utf8_raw(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    truncate_utf8_raw(s, max_bytes).trim_end()
}

/// Ensures document IDs never exceed TalonSearch's `MAX_KEY_BYTES` (512-byte) text-ID limit.
/// When a URL exceeds 512 bytes, truncates on a UTF-8 boundary and appends a deterministic
/// `~<16-hex>` hash suffix so `id.len() <= 512` while keeping the full `url` field intact.
fn bounded_doc_id(raw: &str) -> String {
    const SUFFIX_LEN: usize = 1 + 16; // `~` + 16 lowercase hex digits
    if raw.len() <= MAX_KEY_BYTES {
        return raw.to_owned();
    }
    let hash = xxh64(raw.as_bytes());
    let prefix = truncate_utf8_raw(raw, MAX_KEY_BYTES - SUFFIX_LEN);
    format!("{prefix}~{hash:016x}")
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

/// Extracts `<title>` and `<meta name="description" content="...">` from an HTML document,
/// applying the same skipped-element, raw-text, and `data-*-ignore` subtree rules as content
/// extraction.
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
                // Always scan raw-text `<script>` / `<style>` to their closing tag, even inside
                // an ignored subtree, so `</div>` in JS/CSS strings cannot end skipping early.
                if !tag.is_end && is_raw_text_tag(&tag.name) {
                    cursor.skip_raw_text(&tag.name);
                    continue;
                }
                if skip.consume(&tag) {
                    continue;
                }
                if !tag.is_end && (is_always_skipped_tag(&tag.name) || has_ignore_attr(tag.attrs)) {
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
        if !tag.is_end && is_raw_text_tag(&tag.name) {
            cursor.skip_raw_text(&tag.name);
            continue;
        }
        if skip.consume(&tag) {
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
                if !tag.is_end && is_raw_text_tag(&tag.name) {
                    cursor.skip_raw_text(&tag.name);
                    continue;
                }
                if skip.consume(&tag) {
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

        // Strip HTML comments BEFORE checking fenced code blocks so commented-out Markdown
        // examples are never indexed.
        let clean_line = strip_md_html_comments(line, &mut in_html_comment);

        if let Some((fch, flen)) = parse_opening_fence(&clean_line) {
            push_code_sep(&mut current.code);
            fence = Some((fch, flen));
            continue;
        }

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

/// Strips HTML comments (`<!-- ... -->`, including multi-line comments) from a Markdown line
/// while leaving inline backtick code spans (such as `` `<!-- example -->` ``) intact.
fn strip_md_html_comments(line: &str, in_comment: &mut bool) -> String {
    if !*in_comment && !line.contains("<!--") {
        return line.to_owned();
    }
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if *in_comment {
            if let Some(end) = find_bytes(&bytes[i..], b"-->") {
                i += end + 3;
                *in_comment = false;
            } else {
                break;
            }
        } else if bytes[i] == b'`' {
            // Preserve inline code spans verbatim so `` `<!-- ... -->` `` is not treated as a comment.
            let start = i;
            let mut ticks = 0usize;
            while i < bytes.len() && bytes[i] == b'`' {
                ticks += 1;
                i += 1;
            }
            let mut j = i;
            let mut closed = None;
            while j < bytes.len() {
                if bytes[j] == b'`' {
                    let mut k = 0usize;
                    while j + k < bytes.len() && bytes[j + k] == b'`' {
                        k += 1;
                    }
                    if k == ticks {
                        closed = Some(j + k);
                        break;
                    }
                    j += k;
                } else {
                    j += 1;
                }
            }
            let end = closed.unwrap_or(i);
            out.push_str(&line[start..end]);
            i = end;
        } else if bytes[i..].starts_with(b"<!--") {
            *in_comment = true;
            i += 4;
        } else {
            let ch = line[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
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

struct InlinePairs {
    close_bracket: HashMap<usize, usize>,
    close_paren: HashMap<usize, usize>,
    code_spans: HashMap<usize, (usize, usize)>,
}

/// Precomputes matching `[`/`]`, `(`/`)`, and backtick code spans in strictly O(N) time so
/// [`strip_inline_markdown`] never backtracks quadratically on unmatched brackets or parens.
fn precompute_inline_pairs(chars: &[char]) -> InlinePairs {
    let mut close_bracket: HashMap<usize, usize> = HashMap::new();
    let mut close_paren: HashMap<usize, usize> = HashMap::new();
    let mut code_spans: HashMap<usize, (usize, usize)> = HashMap::new();

    let mut bracket_stack: Vec<usize> = Vec::new();
    let mut paren_stack: Vec<usize> = Vec::new();
    let mut unclosed_ticks: HashSet<usize> = HashSet::new();

    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '\\' if i + 1 < chars.len() => {
                i += 2;
            }
            '`' => {
                let start = i;
                let mut ticks = 0usize;
                while i + ticks < chars.len() && chars[i + ticks] == '`' {
                    ticks += 1;
                }
                let content_start = i + ticks;
                if unclosed_ticks.contains(&ticks) {
                    i = content_start;
                    continue;
                }
                let mut j = content_start;
                let mut found = None;
                while j < chars.len() {
                    if chars[j] == '`' {
                        let mut k = 0usize;
                        while j + k < chars.len() && chars[j + k] == '`' {
                            k += 1;
                        }
                        if k == ticks {
                            found = Some((j, j + k));
                            break;
                        }
                        j += k;
                    } else {
                        j += 1;
                    }
                }
                if let Some((end, after)) = found {
                    code_spans.insert(start, (end, after));
                    i = after;
                } else {
                    unclosed_ticks.insert(ticks);
                    i = content_start;
                }
            }
            '[' => {
                bracket_stack.push(i);
                i += 1;
            }
            ']' => {
                if let Some(open) = bracket_stack.pop() {
                    close_bracket.insert(open, i);
                }
                i += 1;
            }
            '(' => {
                paren_stack.push(i);
                i += 1;
            }
            ')' => {
                if let Some(open) = paren_stack.pop() {
                    close_paren.insert(open, i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }

    InlinePairs { close_bracket, close_paren, code_spans }
}

/// Checks in O(1) whether `[` at `open_bracket` starts `[label](url)` or `[label][ref]`, returning
/// `(close_bracket_idx, after_link_idx)`.
fn link_tail_at(
    chars: &[char],
    open_bracket: usize,
    pairs: &InlinePairs,
) -> Option<(usize, usize)> {
    let close = *pairs.close_bracket.get(&open_bracket)?;
    let next = close + 1;
    if next >= chars.len() {
        return None;
    }
    if chars[next] == '(' {
        let end = *pairs.close_paren.get(&next)?;
        Some((close, end + 1))
    } else if chars[next] == '[' {
        let end = *pairs.close_bracket.get(&next)?;
        Some((close, end + 1))
    } else {
        None
    }
}

/// Linear-time single-pass inline Markdown stripper (`[text](url)`, `![alt](url)`, `` `code` ``,
/// `**bold**`, `*em*`, `_em_`, `~~strike~~`, and backslash escapes) that preserves snake_case
/// identifiers and never recurses or backtracks on unmatched brackets.
fn strip_inline_markdown(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let pairs = precompute_inline_pairs(&chars);
    let mut skip_at: HashMap<usize, usize> = HashMap::new();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < chars.len() {
        if let Some(&jump_to) = skip_at.get(&i) {
            i = jump_to;
            continue;
        }
        match chars[i] {
            '\\' if i + 1 < chars.len() && chars[i + 1].is_ascii_punctuation() => {
                out.push(chars[i + 1]);
                i += 2;
            }
            '`' => {
                let mut ticks = 0usize;
                while i + ticks < chars.len() && chars[i + ticks] == '`' {
                    ticks += 1;
                }
                if let Some(&(end, after)) = pairs.code_spans.get(&i) {
                    let inner: String = chars[i + ticks..end].iter().collect();
                    out.push_str(inner.trim());
                    i = after;
                } else {
                    for _ in 0..ticks {
                        out.push('`');
                    }
                    i += ticks;
                }
            }
            '!' if i + 1 < chars.len() && chars[i + 1] == '[' => {
                if let Some((close, after)) = link_tail_at(&chars, i + 1, &pairs) {
                    skip_at.insert(close, after);
                    i += 2;
                } else {
                    out.push('!');
                    i += 1;
                }
            }
            '[' => {
                if let Some((close, after)) = link_tail_at(&chars, i, &pairs) {
                    skip_at.insert(close, after);
                    i += 1;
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

/// Computes a GitHub-compatible heading anchor slug: lowercase, strip punctuation while keeping
/// Unicode letters, numbers, hyphens, and underscores, and map each space to `-`.
fn github_slug(heading: &str) -> String {
    let mut slug = String::with_capacity(heading.len());
    for ch in heading.trim().chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                slug.push(lower);
            }
        } else if ch == '-' || ch == '_' {
            slug.push(ch);
        } else if ch.is_whitespace() {
            slug.push('-');
        }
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

    let shared_title = SharedStr::new(truncate_utf8(page_title, MAX_TITLE_BYTES));
    let shared_page_url = SharedStr::new(page_url);

    let has_named_sections = split_sections && drafts.iter().skip(1).any(|d| d.anchor.is_some());
    let mut seen_anchors: HashMap<String, usize> = HashMap::new();
    let mut docs = Vec::with_capacity(drafts.len());

    for (idx, draft) in drafts.into_iter().enumerate() {
        let body = collapse_ws(&draft.body);
        let code = clean_code(&draft.code);
        let section_raw = collapse_ws(&draft.section);
        let section = truncate_utf8(&section_raw, MAX_TITLE_BYTES).to_owned();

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
                let encoded = percent_encode_component(&anchor);
                let unique = unique_slug(&encoded, &mut seen_anchors);
                format!("{page_url}#{unique}")
            }
            None => page_url.to_owned(),
        };

        docs.push(SiteDoc {
            id: bounded_doc_id(&url),
            title: shared_title.clone(),
            section,
            code,
            body,
            url,
            page_url: shared_page_url.clone(),
        });
    }

    // Ensure every page yields at least one document when it has a title.
    if docs.is_empty() && !shared_title.is_empty() {
        docs.push(SiteDoc {
            id: bounded_doc_id(page_url),
            title: shared_title,
            section: String::new(),
            code: String::new(),
            body: meta_description.to_owned(),
            url: page_url.to_owned(),
            page_url: shared_page_url,
        });
    }

    docs
}

// ---------------------------------------------------------------------------
// Output validation and streaming writers (new destinations only, never destructive)
// ---------------------------------------------------------------------------

/// Resolves a path's own location (canonicalizing its deepest existing parent without following
/// a final symlink) so overlap checks catch both symlinks inside `--out` and normal paths.
fn resolve_path_location(path: &Path) -> io::Result<PathBuf> {
    let abs = std::path::absolute(path)?;
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }

    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let Some(leaf) = normalized.file_name().map(std::ffi::OsStr::to_os_string) else {
        return Ok(fs::canonicalize(&normalized).unwrap_or(normalized));
    };
    tail.push(leaf);
    let mut cur = normalized.parent();
    while let Some(dir) = cur {
        if let Ok(canon) = fs::canonicalize(dir) {
            let mut out = canon;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return Ok(out);
        }
        let Some(name) = dir.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        cur = dir.parent();
    }
    Ok(normalized)
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

/// Validates normalized `--out` and `--ndjson` destinations before anything is created or written.
/// Both targets must be new (non-existent) and non-overlapping.
fn validate_output_destinations(out_dir: Option<&Path>, ndjson: Option<&Path>) -> io::Result<()> {
    if let Some(out) = out_dir {
        match fs::symlink_metadata(out) {
            Ok(_) => {
                return Err(fail(format!(
                    "{} already exists; choose a new directory or remove it first",
                    out.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }

    if let Some(path) = ndjson.filter(|p| *p != Path::new("-")) {
        match fs::symlink_metadata(path) {
            Ok(_) => {
                return Err(fail(format!("{} already exists", path.display())));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        if let Some(out) = out_dir {
            let resolved_out = resolve_path_location(out)?;
            let mut ndjson_candidates = vec![resolve_path_location(path)?];
            if let Ok(canon) = fs::canonicalize(path) {
                if canon != ndjson_candidates[0] {
                    ndjson_candidates.push(canon);
                }
            }
            for resolved_ndjson in &ndjson_candidates {
                if paths_overlap(&resolved_out, resolved_ndjson) {
                    return Err(fail(format!(
                        "--ndjson {} cannot be the same as or inside --out {}",
                        path.display(),
                        out.display()
                    )));
                }
            }
        }
    }

    Ok(())
}

/// Streaming index writer that builds exclusively into a brand-new `--out` directory created via
/// atomic `fs::create_dir`, never touching or removing any pre-existing directory.
struct FreshIndex {
    out: PathBuf,
    parent: PathBuf,
    engine: Option<TalonEngine>,
    batch: Vec<talonsearch_core::DocInput>,
    batch_bytes: usize,
}

impl FreshIndex {
    fn create(out: &Path, language: StemmerMode) -> io::Result<Self> {
        let parent =
            out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")).to_owned();
        fs::create_dir_all(&parent)?;
        fs::create_dir(out).map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => fail(format!(
                "{} already exists; choose a new directory or remove it first",
                out.display()
            )),
            _ => e,
        })?;

        let schema = site_schema(language);
        let engine = match TalonEngine::create_empty(out, schema) {
            Ok(eng) => eng,
            Err(e) => {
                // Safe: `out` was just created exclusively by our `fs::create_dir` above.
                let _ = fs::remove_dir_all(out);
                return Err(e);
            }
        };

        Ok(Self {
            out: out.to_owned(),
            parent,
            engine: Some(engine),
            batch: Vec::new(),
            batch_bytes: 0,
        })
    }

    fn push_doc(&mut self, doc: &SiteDoc) -> io::Result<()> {
        let eng = self.engine.as_ref().expect("engine open until commit/abort");
        let mut map = Map::with_capacity(7);
        map.insert("id".to_owned(), Value::String(doc.id.clone()));
        map.insert("title".to_owned(), Value::String(doc.title.as_str().to_owned()));
        map.insert("section".to_owned(), Value::String(doc.section.clone()));
        map.insert("code".to_owned(), Value::String(doc.code.clone()));
        map.insert("body".to_owned(), Value::String(doc.body.clone()));
        map.insert("url".to_owned(), Value::String(doc.url.clone()));
        map.insert("page_url".to_owned(), Value::String(doc.page_url.as_str().to_owned()));
        let mapped =
            eng.mapper().read_doc(&map).map_err(|e| fail(format!("document {}: {e}", doc.id)))?;
        self.batch.push(mapped);
        self.batch_bytes += doc.text_bytes();
        if self.batch.len() >= INDEX_BATCH_DOCS || self.batch_bytes >= INDEX_BATCH_BYTES {
            self.flush_batch()?;
        }
        Ok(())
    }

    fn flush_batch(&mut self) -> io::Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        let eng = self.engine.as_ref().expect("engine open until commit/abort");
        let batch = std::mem::take(&mut self.batch);
        self.batch_bytes = 0;
        eng.upsert_batch_live(batch)?;
        Ok(())
    }

    fn commit(mut self) -> io::Result<()> {
        if let Err(e) = self.flush_batch() {
            self.abort();
            return Err(e);
        }
        let eng = self.engine.take().expect("engine open until commit");
        let compacted = eng.compact(1);
        drop(eng);
        if let Err(e) = compacted {
            let _ = fs::remove_dir_all(&self.out);
            return Err(e);
        }
        let _ = talonsearch_core::sync_dir(&self.parent);
        Ok(())
    }

    fn abort(mut self) {
        drop(self.engine.take());
        // Safe: `self.out` was exclusively created by `FreshIndex::create`.
        let _ = fs::remove_dir_all(&self.out);
    }
}

/// Streaming NDJSON writer that claims absent file targets exclusively at publication via
/// `create_new(true)`, matching `talonsearch export` without overwriting existing files.
enum StagedNdjson {
    Stdout(io::BufWriter<io::Stdout>),
    File { target: PathBuf, parent: PathBuf, part: PathBuf, writer: io::BufWriter<File> },
}

impl StagedNdjson {
    fn prepare(target: &Path) -> io::Result<Self> {
        if target == Path::new("-") {
            return Ok(Self::Stdout(io::BufWriter::new(io::stdout())));
        }
        match fs::symlink_metadata(target) {
            Ok(_) => return Err(fail(format!("{} already exists", target.display()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_owned();
        fs::create_dir_all(&parent)?;
        let file_name = target.file_name().unwrap_or_default().to_string_lossy();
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

        Ok(Self::File { target: target.to_owned(), parent, part, writer: io::BufWriter::new(file) })
    }

    fn write_doc(&mut self, doc: &SiteDoc) -> io::Result<()> {
        match self {
            Self::Stdout(w) => {
                serde_json::to_writer(&mut *w, doc).map_err(io::Error::other)?;
                writeln!(w)
            }
            Self::File { writer, .. } => {
                serde_json::to_writer(&mut *writer, doc).map_err(io::Error::other)?;
                writeln!(writer)
            }
        }
    }

    fn commit(self) -> io::Result<()> {
        match self {
            Self::Stdout(mut w) => w.flush(),
            Self::File { target, parent, part, mut writer } => {
                let sync_res = (|| -> io::Result<()> {
                    writer.flush()?;
                    writer.into_inner().map_err(io::IntoInnerError::into_error)?.sync_all()?;
                    Ok(())
                })();
                if let Err(e) = sync_res {
                    let _ = fs::remove_file(&part);
                    return Err(e);
                }
                // Exclusively claim the absent destination so concurrent files are never clobbered.
                if let Err(e) = private().create_new(true).open(&target) {
                    let _ = fs::remove_file(&part);
                    return Err(match e.kind() {
                        io::ErrorKind::AlreadyExists => {
                            fail(format!("{} already exists", target.display()))
                        }
                        _ => e,
                    });
                }
                if let Err(e) = fs::rename(&part, &target) {
                    let _ = fs::remove_file(&target);
                    let _ = fs::remove_file(&part);
                    return Err(e);
                }
                let _ = talonsearch_core::sync_dir(&parent);
                Ok(())
            }
        }
    }

    fn abort(self) {
        if let Self::File { part, writer, .. } = self {
            drop(writer);
            let _ = fs::remove_file(&part);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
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
    fn computes_clean_urls_and_percent_encodes_segments_and_fragments() {
        assert_eq!(build_page_url("index.html", FileKind::Html, None), "/");
        assert_eq!(
            build_page_url("guide/install/index.html", FileKind::Html, None),
            "/guide/install/"
        );
        assert_eq!(build_page_url("guide/foo.html", FileKind::Html, None), "/guide/foo.html");
        assert_eq!(build_page_url("index.md", FileKind::Markdown, None), "/");
        assert_eq!(build_page_url("guide/index.md", FileKind::Markdown, None), "/guide/");
        assert_eq!(build_page_url("guide/intro.md", FileKind::Markdown, None), "/guide/intro");

        // Special characters in filenames and base-url preservation.
        assert_eq!(build_page_url("C#-guide.html", FileKind::Html, None), "/C%23-guide.html");
        assert_eq!(
            build_page_url("100%-fast.md", FileKind::Markdown, Some("/docs")),
            "/docs/100%25-fast"
        );
        assert_eq!(
            build_page_url(
                "my dir/C#/index.html",
                FileKind::Html,
                Some("https://example.com/docs/"),
            ),
            "https://example.com/docs/my%20dir/C%23/"
        );

        // Multibyte UTF-8 filenames straddling candidate ASCII suffix offsets must not panic.
        assert_eq!(
            build_page_url("日本語.html", FileKind::Html, None),
            "/%E6%97%A5%E6%9C%AC%E8%AA%9E.html"
        );
        assert_eq!(
            build_page_url("日本語.md", FileKind::Markdown, None),
            "/%E6%97%A5%E6%9C%AC%E8%AA%9E"
        );
        assert_eq!(build_page_url("café.htm", FileKind::Html, None), "/caf%C3%A9.htm");
        assert_eq!(
            build_page_url("a日本/index.html", FileKind::Html, None),
            "/a%E6%97%A5%E6%9C%AC/"
        );

        // Percent-encoded HTML fragment IDs (`#` and `%`).
        let html = r#"<main>
            <h2 id="50%-off">Half Off</h2><p>Discount</p>
            <h2 id="c#-tips">C# Tips</h2><p>Pointers</p>
        </main>"#;
        let docs = extract_html(html, "/C%23-guide.html", "C#-guide", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].url, "/C%23-guide.html#50%25-off");
        assert_eq!(docs[1].url, "/C%23-guide.html#c%23-tips");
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
    fn script_and_style_closing_tags_inside_ignored_subtrees_do_not_end_skip_early() {
        let html = r#"<!doctype html>
<html>
<head>
  <div data-talonsearch-ignore>
    <script>const s = "</div>";</script>
    <title>Leaked Meta Title</title>
    <meta name="description" content="Leaked Meta Desc">
  </div>
  <title>Real Page Title</title>
</head>
<body>
  <nav>
    <script>const navHtml = "</nav>";</script>
    <p>Leaked Nav Text</p>
  </nav>
  <main>
    <div data-talonsearch-ignore>
      <script>const tpl = "</div>";</script>
      <p>Leaked After Script</p>
      <style>.x::after { content: "</div>"; }</style>
      <p>Leaked After Style</p>
    </div>
    <p>Visible Body Content</p>
  </main>
</body>
</html>"#;

        let docs = extract_html(html, "/safe.html", "fallback", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].title, "Real Page Title");
        assert_eq!(docs[0].body, "Visible Body Content");
        for leaked in [
            "Leaked Meta Title",
            "Leaked Meta Desc",
            "Leaked Nav Text",
            "Leaked After Script",
            "Leaked After Style",
        ] {
            assert!(!docs[0].body.contains(leaked) && !docs[0].title.contains(leaked));
        }
    }

    #[test]
    fn html_meta_and_h1_respect_ignore_attributes_and_ignored_ancestors() {
        let html = r#"<!doctype html>
<html>
<head>
  <title data-talonsearch-ignore>Ignored Title</title>
  <meta name="description" content="Ignored direct meta" data-talonsearch-ignore>
  <meta name="description" content="Pagefind ignored meta" data-pagefind-ignore="all">
  <div data-talonsearch-ignore>
    <title>Ignored Ancestor Title</title>
    <meta name="description" content="Ignored ancestor meta">
  </div>
  <meta name="description" content="Visible Description">
</head>
<body>
  <main>
    <h1 data-talonsearch-ignore>Ignored H1</h1>
    <div data-pagefind-ignore><h1>Ignored Ancestor H1</h1></div>
    <h1>Visible H1</h1>
    <p>Real body.</p>
  </main>
</body>
</html>"#;

        let docs = extract_html(html, "/page.html", "fallback", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].title, "Visible H1");
        assert!(docs[0].body.contains("Visible Description"));
        for secret in [
            "Ignored Title",
            "Ignored direct meta",
            "Pagefind ignored meta",
            "Ignored Ancestor Title",
            "Ignored ancestor meta",
            "Ignored H1",
            "Ignored Ancestor H1",
        ] {
            assert!(!docs[0].title.contains(secret) && !docs[0].body.contains(secret));
        }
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
    fn markdown_skips_commented_out_fenced_code_blocks_and_prose() {
        let md = r#"# Guide

Visible intro with `<!-- inline example -->` kept.

<!--
## Commented Heading
Commented prose should not appear.
```bash
echo "commented_out_secret_code"
```
-->

## Real Section

```bash
# Real code comment stays
echo "real_code_output"
```
"#;

        let docs = extract_markdown(md, "/guide", "guide", true);
        assert_eq!(docs.len(), 2, "{docs:#?}");
        assert_eq!(docs[0].url, "/guide");
        assert!(docs[0].body.contains("<!-- inline example -->"));
        assert!(!docs[0].body.contains("Commented prose"));
        assert!(!docs[0].code.contains("commented_out_secret_code"));

        assert_eq!(docs[1].url, "/guide#real-section");
        assert!(docs[1].code.contains("real_code_output"));
        assert!(!docs[1].code.contains("commented_out_secret_code"));
    }

    #[test]
    fn github_slug_matches_github_heading_anchors() {
        assert_eq!(github_slug("Getting Started"), "getting-started");
        assert_eq!(github_slug("Setup & Install"), "setup--install");
        assert_eq!(github_slug("A - B"), "a---b");
        assert_eq!(github_slug("--out flag"), "--out-flag");
        assert_eq!(github_slug("Using page_url"), "using-page_url");
        assert_eq!(github_slug("What's New?"), "whats-new");
        assert_eq!(github_slug("C++ & Rust"), "c--rust");
        assert_eq!(github_slug("Café 2.0"), "café-20");

        let md = "# Top\n\n## Setup & Install\nOne\n\n## Setup & Install\nTwo\n\n## Setup & Install\nThree\n";
        let docs = extract_markdown(md, "/p", "p", true);
        let urls: Vec<&str> = docs.iter().map(|d| d.url.as_str()).collect();
        assert_eq!(urls, vec!["/p#setup--install", "/p#setup--install-1", "/p#setup--install-2"]);
    }

    #[test]
    fn inline_markdown_stripping_is_linear_on_unmatched_brackets() {
        let cases = [
            "[".repeat(50_000),
            "![".repeat(25_000),
            "[a](".repeat(20_000),
            "[a][".repeat(20_000),
            format!("{}{}(url)", "[".repeat(15_000), "]".repeat(15_000)),
            "`".repeat(30_000),
        ];
        for input in cases {
            let started = Instant::now();
            let _ = strip_inline_markdown(&input);
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "strip_inline_markdown took {:?} on {} bytes",
                started.elapsed(),
                input.len()
            );
        }

        // Nested image link still resolves cleanly.
        assert_eq!(
            strip_inline_markdown("See [![Logo](logo.png)](https://example.com) and `page_url`."),
            "See Logo and page_url."
        );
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
    fn long_title_across_many_sections_is_capped_and_shared() {
        use std::fmt::Write as _;
        let huge_title = "T".repeat(128 * 1024);
        let mut html = format!("<html><head><title>{huge_title}</title></head><body><main>");
        for i in 0..2_000 {
            let _ = write!(html, "<h2 id=\"s{i}\">Sec {i}</h2><p>Body {i}</p>");
        }
        html.push_str("</main></body></html>");

        let docs = extract_html(&html, "/big/", "big", true);
        assert_eq!(docs.len(), 2_000);
        assert_eq!(docs[0].title.len(), MAX_TITLE_BYTES);
        assert!(Arc::ptr_eq(&docs[0].title.0, &docs[1_999].title.0));
        assert!(Arc::ptr_eq(&docs[0].page_url.0, &docs[1_999].page_url.0));
    }

    #[test]
    fn long_percent_encoded_urls_cap_doc_id_at_max_key_bytes_and_index_cleanly() {
        let root = temp_dir("long_ids");
        let site = root.join("site");
        let out = root.join("idx");
        let deep = site.join("日本語ディレクトリ").join("さらに長いパス名");
        fs::create_dir_all(&deep).unwrap();

        let long_anchor_a = format!("{}a", "セクション".repeat(40));
        let long_anchor_b = format!("{}b", "セクション".repeat(40));
        let html = format!(
            r#"<title>Localized Long Page</title><main>
            <h2 id="{long_anchor_a}">Alpha Section</h2><p>Alpha unique body token.</p>
            <h2 id="{long_anchor_b}">Beta Section</h2><p>Beta unique body token.</p>
            </main>"#
        );
        fs::write(deep.join("長いファイル名.html"), html).unwrap();

        let extracted = collect_site_docs(&site, Some("/docs"), &[], true, MAX_FILE_BYTES).unwrap();
        assert_eq!(extracted.docs.len(), 2);
        for doc in &extracted.docs {
            assert!(
                doc.url.len() > MAX_KEY_BYTES,
                "expected URL > 512 bytes, got {}",
                doc.url.len()
            );
            assert!(doc.id.len() <= MAX_KEY_BYTES, "doc ID exceeded 512 bytes: {}", doc.id.len());
            assert!(doc.id.contains('~'), "expected hash suffix in {}", doc.id);
        }
        assert_ne!(extracted.docs[0].id, extracted.docs[1].id);

        let opts = SiteOptions {
            site_dir: site.clone(),
            out_dir: Some(out.clone()),
            base_url: Some("/docs".to_owned()),
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: None,
            json: false,
        };
        let summary = run(&opts).unwrap().unwrap();
        assert_eq!(summary.documents, 2);

        let eng = TalonEngine::open(&out).unwrap();
        let req = ParsedSearchRequest {
            query: "Alpha".to_owned(),
            include_docs: true,
            ..Default::default()
        }
        .into_search_request(eng.mapper())
        .unwrap();
        let res = eng.search(&req).unwrap();
        assert_eq!(res.hits.len(), 1);
        let stored_url = eng.mapper().value_of(res.hits[0].doc.as_ref().unwrap(), "url");
        assert_eq!(stored_url, Value::String(extracted.docs[0].url.clone()));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn excludes_prefixes_and_recursive_globs_accurately() {
        let site = temp_dir("excludes");
        fs::create_dir_all(site.join("assets")).unwrap();
        fs::create_dir_all(site.join("assets-guide")).unwrap();
        fs::create_dir_all(site.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(site.join(".git")).unwrap();
        fs::create_dir_all(site.join("guide/sub")).unwrap();

        fs::write(site.join("index.html"), "<title>Home</title><p>Hello</p>").unwrap();
        fs::write(site.join("404.html"), "<title>Not Found</title><p>Missing</p>").unwrap();
        fs::write(site.join("root.draft.md"), "# Root Draft").unwrap();
        fs::write(site.join("assets/widget.html"), "<title>Asset</title>").unwrap();
        fs::write(site.join("assets-guide/index.html"), "<title>Assets Guide</title><p>Keep</p>")
            .unwrap();
        fs::write(site.join("node_modules/pkg/index.html"), "<title>Dep</title>").unwrap();
        fs::write(site.join(".git/info.html"), "<title>Git</title>").unwrap();
        fs::write(site.join(".hidden.html"), "<title>Hidden</title>").unwrap();
        fs::write(site.join("guide/post.draft.md"), "# Nested Draft").unwrap();
        fs::write(site.join("guide/sub/deep.draft.md"), "# Deep Draft").unwrap();
        fs::write(site.join("guide/published.md"), "# Published Guide").unwrap();
        fs::write(site.join("notes.txt"), "plain text ignored").unwrap();

        let excludes =
            vec!["/assets".to_owned(), "/404.html".to_owned(), "**/*.draft.md".to_owned()];
        let extracted = collect_site_docs(&site, None, &excludes, true, MAX_FILE_BYTES).unwrap();
        let urls: Vec<&str> = extracted.docs.iter().map(|d| d.url.as_str()).collect();
        assert_eq!(urls, vec!["/assets-guide/", "/guide/published", "/"]);

        let _ = fs::remove_dir_all(&site);
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlinks_inside_site_and_refuses_symlink_roots_and_outputs_including_dot_suffixes() {
        use std::os::unix::fs::symlink;

        let root = temp_dir("symlinks");
        let site = root.join("site");
        let outside = root.join("outside");
        let link_site = root.join("site-link");
        let link_out = root.join("out-link");
        let real_out_target = root.join("real-out-target");
        fs::create_dir_all(&site).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&real_out_target).unwrap();

        fs::write(outside.join("secret.html"), "<title>Secret</title><p>Outside</p>").unwrap();
        fs::write(site.join("index.html"), "<title>Root</title><p>Inside</p>").unwrap();

        symlink(&site, site.join("loop")).unwrap();
        symlink(&outside, site.join("escape")).unwrap();
        symlink(outside.join("secret.html"), site.join("linked.html")).unwrap();
        symlink(&site, &link_site).unwrap();
        symlink(&real_out_target, &link_out).unwrap();

        // Symlinked `<site-dir>` root is refused with no suffix, `/`, `/.`, and `/./`.
        for candidate in [
            link_site.clone(),
            PathBuf::from(format!("{}/", link_site.display())),
            PathBuf::from(format!("{}/.", link_site.display())),
            PathBuf::from(format!("{}/./", link_site.display())),
        ] {
            let err = collect_site_docs(&candidate, None, &[], true, MAX_FILE_BYTES).unwrap_err();
            assert!(err.to_string().contains("symbolic link"), "{}: {err}", candidate.display());
        }

        // Symlinked `--out` (including `out-link/.` and `out-link/./`) is refused without writing.
        for out_candidate in [
            link_out.clone(),
            PathBuf::from(format!("{}/.", link_out.display())),
            PathBuf::from(format!("{}/./", link_out.display())),
        ] {
            let opts = SiteOptions {
                site_dir: site.clone(),
                out_dir: Some(out_candidate.clone()),
                base_url: None,
                exclude: vec![],
                language: StemmerMode::English,
                sections: true,
                ndjson: None,
                json: false,
            };
            assert!(run(&opts).is_err(), "expected refusal for {}", out_candidate.display());
        }
        assert!(fs::read_dir(&real_out_target).unwrap().next().is_none());

        // Real root skips internal symlinks cleanly.
        let extracted = collect_site_docs(&site, None, &[], true, MAX_FILE_BYTES).unwrap();
        assert_eq!(extracted.pages, 1);
        assert_eq!(extracted.docs.len(), 1);
        assert_eq!(extracted.docs[0].title, "Root");

        let _ = fs::remove_dir_all(&root);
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
    fn rejects_existing_or_overlapping_outputs_and_concurrent_ndjson_creation() {
        let root = temp_dir("overlap");
        let site = root.join("site");
        let fresh_out = root.join("fresh-idx");
        let existing_out = root.join("existing-idx");
        fs::create_dir_all(&site).unwrap();
        fs::write(site.join("index.html"), "<title>Home</title><p>Hello</p>").unwrap();

        let base_opts = SiteOptions {
            site_dir: site.clone(),
            out_dir: Some(existing_out.clone()),
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: None,
            json: false,
        };
        run(&base_opts).unwrap();
        let before_manifest = fs::read(existing_out.join("manifest.json")).unwrap();

        // Existing `--out` is refused without touching it or creating `--ndjson`.
        let outside_ndjson = root.join("outside.ndjson");
        let err = run(&SiteOptions {
            ndjson: Some(outside_ndjson.display().to_string()),
            ..base_opts.clone()
        })
        .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(fs::read(existing_out.join("manifest.json")).unwrap(), before_manifest);
        assert!(!outside_ndjson.exists());

        // `--ndjson` inside non-existent `--out` (with `..` indirection) is rejected before creation.
        let indirect = fresh_out.join("sub").join("..").join("docs.ndjson");
        let err = run(&SiteOptions {
            out_dir: Some(fresh_out.clone()),
            ndjson: Some(indirect.display().to_string()),
            ..base_opts
        })
        .unwrap_err();
        assert!(err.to_string().contains("--ndjson"), "{err}");
        assert!(!fresh_out.exists(), "fresh --out directory must not be created");

        // Concurrent creation of `--ndjson` target before commit fails and preserves the other file.
        let raced = root.join("raced.ndjson");
        let mut staged = StagedNdjson::prepare(&raced).unwrap();
        staged
            .write_doc(&SiteDoc {
                id: "/".to_owned(),
                title: SharedStr::new("Home"),
                section: String::new(),
                code: String::new(),
                body: "Hello".to_owned(),
                url: "/".to_owned(),
                page_url: SharedStr::new("/"),
            })
            .unwrap();
        fs::write(&raced, "concurrently-created").unwrap();
        let err = staged.commit().unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(fs::read_to_string(&raced).unwrap(), "concurrently-created");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn indexes_html_and_markdown_site_and_searches_with_talon_engine() {
        let root = temp_dir("e2e");
        let site = root.join("site");
        let out = root.join("index");
        let out_no_sections = root.join("index-no-sections");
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

        // Re-running into the same `--out` refuses without modifying it.
        assert!(run(&opts).is_err());

        // Running with `--no-sections` into a new `--out` writes one doc per page.
        let opts_no_sections = SiteOptions {
            out_dir: Some(out_no_sections.clone()),
            sections: false,
            ndjson: None,
            ..opts
        };
        let summary2 = run(&opts_no_sections).unwrap().unwrap();
        assert_eq!(summary2.pages, 3);
        assert_eq!(summary2.documents, 3);

        let eng2 = TalonEngine::open(&out_no_sections).unwrap();
        assert_eq!(eng2.sizes().documents, 3);
        drop(eng2);

        let _ = fs::remove_dir_all(&root);
    }
}

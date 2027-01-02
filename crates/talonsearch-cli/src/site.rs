//! `talonsearch index-site`: extract static HTML and Markdown pages into a new TalonSearch index
//! (or JSON / NDJSON) without external dependencies.

use crate::backup::private;
use crate::config::fail;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::ops::Deref;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use talonsearch_core::freeze::create_private_dir;
use talonsearch_core::mapping::{xxh64, MAX_KEY_BYTES};
use talonsearch_core::own::MAX_TEXT_VALUE_BYTES;
use talonsearch_core::{
    decode_attr_entities, decode_html_entities, is_combining_mark, DocInput, DocMapper, FieldList,
    IndexSchema, StemmerMode, TalonEngine,
};

/// Maximum bytes read from any single HTML or Markdown file (16 MiB).
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum byte length kept for a page title or section heading.
const MAX_TITLE_BYTES: usize = 4 * 1024;
/// Number of documents buffered before flushing a batch to the engine.
const INDEX_BATCH_DOCS: usize = 32_768;
/// Approximate text bytes buffered before flushing a batch to the engine (64 MiB).
const INDEX_BATCH_BYTES: usize = 64 * 1024 * 1024;
/// Minimum file count before engaging parallel Rayon extraction waves.
const PARALLEL_MIN_FILES: usize = 16;
/// Maximum number of files processed per bounded parallel extraction wave.
const PARALLEL_WAVE_FILES: usize = 256;
/// Maximum cumulative raw file bytes grouped into one parallel extraction wave (4 MiB).
const PARALLEL_WAVE_BYTES: u64 = 4 * 1024 * 1024;
/// Files above this byte size stream sequentially in O(1) memory instead of buffering a page's
/// `Vec<SiteDoc>` inside a parallel wave.
const PARALLEL_INLINE_FILE_BYTES: u64 = 512 * 1024;
/// Maximum extracted `SiteDoc` bytes buffered for any single page inside a parallel wave (2 MiB);
/// section-dense files that exceed this cap abort buffering immediately and stream sequentially
/// in O(1) memory.
const PARALLEL_MAX_FILE_DOCS_BYTES: usize = 2 * 1024 * 1024;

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
    run_with_ndjson_stdout(opts, Box::new(io::stdout()))
}

fn run_with_ndjson_stdout(
    opts: &SiteOptions,
    ndjson_stdout: Box<dyn Write>,
) -> io::Result<Option<SiteSummary>> {
    let began = Instant::now();
    let site_root = validate_site_dir(&opts.site_dir)?;

    let norm_out = opts.out_dir.as_deref().map(normalize_output_path).transpose()?;
    let norm_ndjson = opts
        .ndjson
        .as_deref()
        .map(
            |t| if t == "-" { Ok(PathBuf::from("-")) } else { normalize_output_path(Path::new(t)) },
        )
        .transpose()?;

    // Validate both `--out` and `--ndjson` destinations before creating or writing either.
    validate_output_destinations(norm_out.as_deref(), norm_ndjson.as_deref())?;

    if opts.json {
        let mut out = io::BufWriter::new(io::stdout().lock());
        let mut first = true;
        let stats = stream_site_docs(
            &site_root,
            opts.base_url.as_deref(),
            &opts.exclude,
            opts.sections,
            MAX_FILE_BYTES,
            |doc| {
                if first {
                    writeln!(out, "[")?;
                    first = false;
                } else {
                    writeln!(out, ",")?;
                }
                serde_json::to_writer_pretty(&mut out, &doc).map_err(io::Error::other)?;
                Ok(())
            },
        )?;
        if first {
            writeln!(out, "[]")?;
        } else {
            writeln!(out)?;
            writeln!(out, "]")?;
        }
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
        Some(target) => match StagedNdjson::prepare_with_stdout(target, ndjson_stdout) {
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
                index.push_doc(doc)?;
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

    // Flush and sync staged NDJSON BEFORE publishing the index so a failing NDJSON flush (such
    // as `--ndjson - > /dev/full`) leaves `--out` absent and allows clean retry; compact the
    // staged index BEFORE publishing a file NDJSON target so a compaction failure publishes
    // neither output.
    if let Some(w) = ndjson_writer.as_mut() {
        if let Err(e) = w.flush_and_sync() {
            if let Some(w) = ndjson_writer.take() {
                w.abort();
            }
            if let Some(idx) = index_writer.take() {
                idx.abort();
            }
            return Err(e);
        }
    }
    if let Some(idx) = index_writer.as_mut() {
        if let Err(e) = idx.finish_compaction() {
            if let Some(w) = ndjson_writer.take() {
                w.abort();
            }
            if let Some(idx) = index_writer.take() {
                idx.abort();
            }
            return Err(e);
        }
    }
    let published_ndjson = if let Some(w) = ndjson_writer {
        match w.commit_flushed() {
            Ok(path) => path,
            Err(e) => {
                if let Some(idx) = index_writer {
                    idx.abort();
                }
                return Err(e);
            }
        }
    } else {
        None
    };
    if let Some(idx) = index_writer {
        if let Err(e) = idx.publish() {
            if let Some(path) = published_ndjson {
                let _ = fs::remove_file(path);
            }
            return Err(e);
        }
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

/// Returns the number of leading components in an absolute path that belong to trusted
/// environment/OS roots (`current_dir`, `temp_dir`, or macOS `/var`, `/tmp`, `/etc`), always
/// leaving at least the final component unchecked so the target itself is always inspected.
fn trusted_ancestor_depth(normalized: &Path) -> usize {
    let total = normalized.components().count();
    let max_skip = total.saturating_sub(1);
    let mut skip = 0usize;

    if let Ok(cwd) = std::env::current_dir() {
        let cwd_norm = normalize_target_path(&cwd);
        if normalized.starts_with(&cwd_norm) {
            skip = skip.max(cwd_norm.components().count());
        }
    }
    let tmp_norm = normalize_target_path(&std::env::temp_dir());
    if normalized.starts_with(&tmp_norm) {
        skip = skip.max(tmp_norm.components().count());
    }
    #[cfg(target_os = "macos")]
    for os_alias in [Path::new("/var"), Path::new("/tmp"), Path::new("/etc")] {
        if normalized.starts_with(os_alias) {
            skip = skip.max(2);
        }
    }

    skip.min(max_skip)
}

/// Refuses any symbolic link component along `normalized` (both intermediate existing prefixes and
/// the final component itself). For relative paths, every component prefix is inspected; for
/// absolute paths, OS/environment ancestor prefixes above `current_dir` / `temp_dir` are skipped
/// while the target itself is always inspected.
fn refuse_symlink_components(normalized: &Path, display: &Path) -> io::Result<()> {
    let skip_depth = if normalized.is_absolute() { trusted_ancestor_depth(normalized) } else { 0 };
    let mut prefix = PathBuf::new();
    for (idx, comp) in normalized.components().enumerate() {
        prefix.push(comp.as_os_str());
        let depth = idx + 1;
        if matches!(comp, Component::Prefix(_) | Component::RootDir | Component::CurDir) {
            continue;
        }
        if depth <= skip_depth {
            continue;
        }
        match fs::symlink_metadata(&prefix) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(fail(format!(
                    "{} contains a symbolic link ({}); pass a real directory",
                    display.display(),
                    prefix.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Validates and lexically normalizes an output destination (`--out` or `--ndjson`) before any
/// parent directories are created. Refuses symlinks encountered before collapsing `..` (such as
/// `existing_link/../safe`), resolves `..` / `.` onto an absolute `..`-free path, and refuses any
/// symlink component on the resolved path (catching `new/../linked/index` before `create_dir_all`
/// can ever create `new` or follow `linked`).
fn normalize_output_path(raw: &Path) -> io::Result<PathBuf> {
    let raw_norm = normalize_target_path(raw);
    refuse_symlink_components(&raw_norm, raw)?;

    let abs = std::path::absolute(&raw_norm)?;
    let mut clean = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = clean.pop();
            }
            other => clean.push(other.as_os_str()),
        }
    }
    refuse_symlink_components(&clean, raw)?;
    Ok(clean)
}

/// Validates `<site-dir>` without following any symlink at the root or in its parent path
/// (including `link/`, `link/.`, `link/./`, and `link/sub`).
fn validate_site_dir(site_dir: &Path) -> io::Result<PathBuf> {
    let normalized = normalize_target_path(site_dir);
    refuse_symlink_components(&normalized, site_dir)?;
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

struct PlannedFile {
    rel_path: String,
    abs_path: PathBuf,
    kind: FileKind,
    page_url: String,
}

enum ParallelPageOutcome {
    Docs(Vec<SiteDoc>),
    SkippedLarge,
    StreamSequentially,
}

/// Computes the exclusive end index of the next bounded parallel wave starting at `start`,
/// capping each wave by both `max_files` and `max_bytes` while always taking at least one file.
fn next_wave_end(file_sizes: &[u64], start: usize, max_files: usize, max_bytes: u64) -> usize {
    let limit = file_sizes.len().min(start.saturating_add(max_files.max(1)));
    let mut end = start;
    let mut wave_bytes = 0u64;
    while end < limit {
        let next_size = file_sizes[end];
        if end > start && wave_bytes.saturating_add(next_size) > max_bytes {
            break;
        }
        wave_bytes = wave_bytes.saturating_add(next_size);
        end += 1;
    }
    end
}

fn read_and_extract_page_for_wave(
    file_plan: &PlannedFile,
    sections: bool,
    max_file_bytes: u64,
    max_doc_bytes: usize,
    scratch: &mut MdInlineScratch,
) -> io::Result<ParallelPageOutcome> {
    let file = File::open(&file_plan.abs_path)?;
    let meta_len = file.metadata()?.len();
    if meta_len > max_file_bytes {
        return Ok(ParallelPageOutcome::SkippedLarge);
    }
    if meta_len > PARALLEL_INLINE_FILE_BYTES {
        return Ok(ParallelPageOutcome::StreamSequentially);
    }
    let mut buf = Vec::with_capacity(meta_len as usize);
    file.take(max_file_bytes.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_file_bytes {
        return Ok(ParallelPageOutcome::SkippedLarge);
    }
    let text = String::from_utf8(buf)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    let stem = fallback_title_from_rel(&file_plan.rel_path);
    let mut docs = Vec::new();
    let mut docs_bytes = 0usize;
    let mut overflowed = false;
    let mut collect = |doc: SiteDoc| -> io::Result<()> {
        let added = doc.text_bytes().saturating_add(std::mem::size_of::<SiteDoc>());
        docs_bytes = docs_bytes.saturating_add(added);
        if docs_bytes > max_doc_bytes {
            overflowed = true;
            return Err(io::Error::other("parallel wave doc budget exceeded"));
        }
        docs.push(doc);
        Ok(())
    };
    let res = match file_plan.kind {
        FileKind::Html => {
            stream_html_docs(&text, &file_plan.page_url, &stem, sections, &mut collect)
        }
        FileKind::Markdown => stream_markdown_docs_with_scratch(
            &text,
            &file_plan.page_url,
            &stem,
            sections,
            scratch,
            &mut collect,
        ),
    };
    if overflowed {
        return Ok(ParallelPageOutcome::StreamSequentially);
    }
    res?;
    Ok(ParallelPageOutcome::Docs(docs))
}

fn emit_deduped_doc(
    mut doc: SiteDoc,
    seen_id_hashes: &mut FxHashSet<u64>,
    stats: &mut WalkStats,
    on_doc: &mut impl FnMut(SiteDoc) -> io::Result<()>,
) -> io::Result<()> {
    let hash = xxh64(doc.id.as_bytes());
    if !seen_id_hashes.insert(hash) {
        let base_id = doc.id.clone();
        let mut suffix = 1usize;
        loop {
            let candidate = bounded_doc_id(&format!("{base_id}-{suffix}"));
            if seen_id_hashes.insert(xxh64(candidate.as_bytes())) {
                doc.id = candidate;
                break;
            }
            suffix += 1;
        }
    }
    stats.documents += 1;
    on_doc(doc)
}

fn stream_planned_page_sequential(
    file_plan: &PlannedFile,
    sections: bool,
    max_file_bytes: u64,
    scratch: &mut MdInlineScratch,
    seen_id_hashes: &mut FxHashSet<u64>,
    stats: &mut WalkStats,
    on_doc: &mut impl FnMut(SiteDoc) -> io::Result<()>,
) -> io::Result<()> {
    let Some(text) = read_file_capped(&file_plan.abs_path, &file_plan.rel_path, max_file_bytes)?
    else {
        stats.skipped_large += 1;
        return Ok(());
    };
    stats.pages += 1;
    let stem = fallback_title_from_rel(&file_plan.rel_path);
    let mut emit = |doc: SiteDoc| emit_deduped_doc(doc, seen_id_hashes, stats, on_doc);
    match file_plan.kind {
        FileKind::Html => {
            stream_html_docs(&text, &file_plan.page_url, &stem, sections, &mut emit)?;
        }
        FileKind::Markdown => {
            stream_markdown_docs_with_scratch(
                &text,
                &file_plan.page_url,
                &stem,
                sections,
                scratch,
                &mut emit,
            )?;
        }
    }
    Ok(())
}

/// Walks `site_dir` deterministically and streams every extracted document to `on_doc`.
fn stream_site_docs(
    site_dir: &Path,
    base_url: Option<&str>,
    excludes: &[String],
    sections: bool,
    max_file_bytes: u64,
    on_doc: impl FnMut(SiteDoc) -> io::Result<()>,
) -> io::Result<WalkStats> {
    stream_site_docs_inner(site_dir, base_url, excludes, sections, max_file_bytes, true, on_doc)
}

fn stream_site_docs_inner(
    site_dir: &Path,
    base_url: Option<&str>,
    excludes: &[String],
    sections: bool,
    max_file_bytes: u64,
    allow_parallel: bool,
    mut on_doc: impl FnMut(SiteDoc) -> io::Result<()>,
) -> io::Result<WalkStats> {
    let rules: Vec<ExcludeRule> = excludes.iter().filter_map(|p| ExcludeRule::parse(p)).collect();
    let mut files: Vec<(String, PathBuf, FileKind)> = Vec::new();
    walk_dir(site_dir, "", &rules, &mut files)?;

    // Validate all encoded page URLs against `MAX_TEXT_VALUE_BYTES` (4096) up front so `--out`,
    // `--ndjson`, and `--json` enforce the exact same filter-value limit before emitting anything.
    let mut planned: Vec<PlannedFile> = Vec::with_capacity(files.len());
    for (rel_path, abs_path, kind) in files {
        let page_url = build_page_url(&rel_path, kind, base_url);
        if page_url.len() > MAX_TEXT_VALUE_BYTES {
            return Err(fail(format!(
                "encoded page URL for /{rel_path} is {} bytes, exceeding TalonSearch's {MAX_TEXT_VALUE_BYTES}-byte filter limit",
                page_url.len()
            )));
        }
        planned.push(PlannedFile { rel_path, abs_path, kind, page_url });
    }

    let mut stats = WalkStats::default();
    let mut seen_id_hashes: FxHashSet<u64> = FxHashSet::default();
    let mut scratch = MdInlineScratch::default();

    if !allow_parallel || planned.len() < PARALLEL_MIN_FILES {
        for file_plan in &planned {
            stream_planned_page_sequential(
                file_plan,
                sections,
                max_file_bytes,
                &mut scratch,
                &mut seen_id_hashes,
                &mut stats,
                &mut on_doc,
            )?;
        }
        return Ok(stats);
    }

    let file_sizes: Vec<u64> = planned
        .par_iter()
        .map(|p| fs::symlink_metadata(&p.abs_path).map_or(0, |m| m.len()))
        .collect();

    let mut wave_start = 0usize;
    while wave_start < planned.len() {
        let wave_end =
            next_wave_end(&file_sizes, wave_start, PARALLEL_WAVE_FILES, PARALLEL_WAVE_BYTES);
        let wave = &planned[wave_start..wave_end];
        wave_start = wave_end;

        let extracted: Vec<io::Result<ParallelPageOutcome>> = wave
            .par_iter()
            .map_init(MdInlineScratch::default, |worker_scratch, file_plan| {
                read_and_extract_page_for_wave(
                    file_plan,
                    sections,
                    max_file_bytes,
                    PARALLEL_MAX_FILE_DOCS_BYTES,
                    worker_scratch,
                )
            })
            .collect();

        for (file_plan, outcome) in wave.iter().zip(extracted) {
            match outcome? {
                ParallelPageOutcome::SkippedLarge => {
                    talonsearch_core::log!(
                        "talonsearch: skipping /{} (exceeds {max_file_bytes} byte limit)",
                        file_plan.rel_path
                    );
                    stats.skipped_large += 1;
                }
                ParallelPageOutcome::StreamSequentially => {
                    stream_planned_page_sequential(
                        file_plan,
                        sections,
                        max_file_bytes,
                        &mut scratch,
                        &mut seen_id_hashes,
                        &mut stats,
                        &mut on_doc,
                    )?;
                }
                ParallelPageOutcome::Docs(docs) => {
                    stats.pages += 1;
                    for doc in docs {
                        emit_deduped_doc(doc, &mut seen_id_hashes, &mut stats, &mut on_doc)?;
                    }
                }
            }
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
        // Normalize `.` segments and repeated `/` so `./drafts` and `./drafts/**/*.md` match
        // identically to `drafts` and `drafts/**/*.md`.
        let segs: Vec<&str> = cleaned.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
        let norm = if segs.is_empty() { "/".to_owned() } else { format!("/{}", segs.join("/")) };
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
    let meta_len = file.metadata()?.len();
    if meta_len > max_bytes {
        talonsearch_core::log!(
            "talonsearch: skipping /{rel_path} (exceeds {max_bytes} byte limit)"
        );
        return Ok(None);
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta_len.min(max_bytes)).unwrap_or(0));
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
/// ASCII `A-Za-z0-9-._~` verbatim and encoding `#`, `%`, `?`, spaces, and non-ASCII bytes),
/// borrowing `raw` with zero allocation when all bytes are unreserved.
const fn build_unreserved_table() -> [bool; 256] {
    let mut t = [false; 256];
    let mut b = 0usize;
    while b < 256 {
        t[b] = (b as u8).is_ascii_alphanumeric() || matches!(b as u8, b'-' | b'.' | b'_' | b'~');
        b += 1;
    }
    t
}

static UNRESERVED_TABLE: [bool; 256] = build_unreserved_table();

fn percent_encode_component(raw: &str) -> Cow<'_, str> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let bytes = raw.as_bytes();
    if bytes.iter().all(|&b| UNRESERVED_TABLE[usize::from(b)]) {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len() + 8);
    for &b in bytes {
        if UNRESERVED_TABLE[usize::from(b)] {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[(b >> 4) as usize]));
            out.push(char::from(HEX[(b & 0x0f) as usize]));
        }
    }
    Cow::Owned(out)
}

/// Percent-encodes each `/`-separated segment of a relative path while preserving `/` separators.
fn encode_rel_segments(rel: &str) -> String {
    if rel
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'_' | b'~'))
    {
        return rel.to_owned();
    }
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

#[derive(Debug, Clone)]
enum SectionAnchor {
    /// Raw `id` attribute from an HTML heading (encoded & deduplicated in `PageEmitter`).
    RawHtml(String),
    /// Pre-allocated unique GitHub-style slug from Markdown (already deduplicated across H1..H6).
    PreallocatedSlug(String),
}

#[derive(Debug, Default)]
struct SectionDraft {
    anchor: Option<SectionAnchor>,
    section: String,
    body: String,
    body_pending_ws: bool,
    code: String,
}

impl SectionDraft {
    #[inline]
    fn push_body(&mut self, text: &str) {
        append_collapsed_ws(&mut self.body, &mut self.body_pending_ws, text);
    }

    #[inline]
    fn push_body_sep(&mut self) {
        if !self.body.is_empty() {
            self.body_pending_ws = true;
        }
    }
}

/// ASCII-lowercased HTML tag name stored inline on the stack (zero heap allocation for all tag
/// names up to 23 bytes, covering every HTML5/SVG/MathML tag and almost all custom elements).
#[derive(Clone, Debug)]
enum TagName {
    Inline { buf: [u8; 23], len: u8 },
    Heap(Box<str>),
}

impl TagName {
    #[inline]
    fn from_raw(raw: &str) -> Self {
        let bytes = raw.as_bytes();
        if bytes.len() <= 23 {
            let mut buf = [0u8; 23];
            for (dst, &src) in buf.iter_mut().zip(bytes) {
                *dst = src.to_ascii_lowercase();
            }
            Self::Inline { buf, len: bytes.len() as u8 }
        } else {
            Self::Heap(raw.to_ascii_lowercase().into_boxed_str())
        }
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Inline { buf, len } => &buf[..usize::from(*len)],
            Self::Heap(s) => s.as_bytes(),
        }
    }
}

impl PartialEq for TagName {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for TagName {}

impl PartialEq<&[u8]> for TagName {
    #[inline]
    fn eq(&self, other: &&[u8]) -> bool {
        self.as_bytes() == *other
    }
}

#[derive(Debug, Clone)]
struct ParsedTag<'a> {
    name: TagName,
    is_end: bool,
    self_closing: bool,
    attrs: &'a str,
}

const fn is_void_tag(name: &[u8]) -> bool {
    matches!(
        name,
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

const fn is_inline_tag(name: &[u8]) -> bool {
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

const fn is_always_skipped_tag(name: &[u8]) -> bool {
    matches!(name, b"script" | b"style" | b"noscript" | b"template" | b"svg" | b"nav" | b"footer")
}

const fn is_raw_text_tag(name: &[u8]) -> bool {
    matches!(name, b"script" | b"style")
}

const fn is_rcdata_tag(name: &[u8]) -> bool {
    matches!(name, b"textarea" | b"title")
}

/// Foreign elements where HTML5 honors a standalone trailing `/` as self-closing.
const fn is_foreign_self_closing_tag(name: &[u8]) -> bool {
    matches!(name, b"svg" | b"math")
}

/// Linear-time scanner over HTML comments, declarations, tags, and text slices.
struct HtmlCursor<'a> {
    html: &'a str,
    pos: usize,
    trust_quotes: bool,
    no_more_comments: bool,
    no_cdata_close: bool,
}

enum HtmlToken<'a> {
    Text(&'a str),
    Tag(ParsedTag<'a>, usize), // (tag, byte offset where the tag started)
}

impl<'a> HtmlCursor<'a> {
    const fn new(html: &'a str) -> Self {
        Self { html, pos: 0, trust_quotes: true, no_more_comments: false, no_cdata_close: false }
    }

    fn next_token(&mut self) -> Option<HtmlToken<'a>> {
        let bytes = self.html.as_bytes();
        loop {
            if self.pos >= bytes.len() {
                return None;
            }
            if bytes[self.pos] != b'<' {
                let start = self.pos;
                let next_lt = memchr::memchr(b'<', &bytes[start..]);
                self.pos = next_lt.map_or(bytes.len(), |off| start + off);
                return Some(HtmlToken::Text(&self.html[start..self.pos]));
            }

            let start = self.pos;
            let rest = &bytes[start..];

            // Comment: `<!-- ... -->`
            if rest.starts_with(b"<!--") {
                self.pos = self.skip_comment(start);
                continue;
            }
            // CDATA: `<![CDATA[ ... ]]>`
            if rest.starts_with(b"<![CDATA[") {
                let inside = start + 9;
                if !self.no_cdata_close {
                    if let Some(end) = find_bytes(&bytes[inside..], b"]]>") {
                        self.pos = inside + end + 3;
                        return Some(HtmlToken::Text(&self.html[inside..inside + end]));
                    }
                    self.no_cdata_close = true;
                }
                self.pos = inside;
                continue;
            }
            // Processing instruction or declaration (`<!DOCTYPE ...>`, `<?xml ...?>`).
            if matches!(rest.get(1), Some(b'!' | b'?')) {
                if let Some(end) = self.find_tag_end(start + 2) {
                    self.pos = end;
                    continue;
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
            let name = TagName::from_raw(&self.html[name_start..name_end]);
            let attrs = self.html[name_end..tag_end - 1].trim_ascii();
            // Only treat a standalone `/` outside any attribute value as self-closing, and per HTML5
            // never self-close ordinary non-void HTML elements (such as `div` or `h2`).
            let self_closing = !is_end
                && (is_void_tag(name.as_bytes())
                    || (is_foreign_self_closing_tag(name.as_bytes())
                        && scan_attrs(attrs, |_, _| ())));
            self.pos = tag_end;
            return Some(HtmlToken::Tag(ParsedTag { name, is_end, self_closing, attrs }, start));
        }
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
        find_tag_end_in(self.html.as_bytes(), from, &mut self.trust_quotes)
    }

    /// Consumes raw-text (`<script>`, `<style>`) or RCDATA (`<textarea>`, `<title>`) content up
    /// to the matching closing tag (or EOF), returning the inner slice before the closing tag.
    fn consume_until_close(&mut self, tag_name: &[u8]) -> &'a str {
        let start = self.pos;
        let bytes = self.html.as_bytes();
        if let Some((tag_start, after_tag)) =
            find_close_tag_in(bytes, start, tag_name, &mut self.trust_quotes)
        {
            self.pos = after_tag;
            return &self.html[start..tag_start];
        }
        self.pos = bytes.len();
        &self.html[start..]
    }
}

fn find_tag_end_in(bytes: &[u8], from: usize, trust_quotes: &mut bool) -> Option<usize> {
    let mut i = from;
    let mut before = 0u8;
    // Whether tags were passed inside quotes. Each of them would be read as far as this one, so quotes
    // mean nothing from then on.
    let mut passed_a_tag = false;
    while let Some(&b) = bytes.get(i) {
        match b {
            b'>' => return Some(i + 1),
            b'<' => break,
            b'"' | b'\'' if before == b'=' && *trust_quotes => {
                let Some(len) = memchr::memchr(b, &bytes[i + 1..]) else {
                    passed_a_tag = true;
                    break;
                };
                passed_a_tag |= memchr::memchr(b'<', &bytes[i + 1..i + 1 + len]).is_some();
                i += 1 + len;
            }
            _ => {}
        }
        if !b.is_ascii_whitespace() {
            before = b;
        }
        i += 1;
    }
    if passed_a_tag {
        *trust_quotes = false;
        return find_tag_end_in(bytes, from, trust_quotes);
    }
    None
}

fn find_close_tag_in(
    bytes: &[u8],
    from: usize,
    name_bytes: &[u8],
    trust_quotes: &mut bool,
) -> Option<(usize, usize)> {
    let mut at = from;
    while let Some(off) = memchr::memchr(b'<', &bytes[at..]) {
        let tag_start = at + off;
        at = tag_start + 1;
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
            let after_tag =
                find_tag_end_in(bytes, close_start, trust_quotes).unwrap_or(close_start);
            return Some((tag_start, after_tag));
        }
    }
    None
}

#[inline]
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    memchr::memmem::find(haystack, needle)
}

/// Parses HTML attributes from the slice inside `<tag ...>`, calling `on_attr(name, value)` and
/// returning `true` iff a standalone `/` self-closing marker appeared after all attributes.
/// Per HTML5, `/` inside an unquoted attribute value (such as `data-url=/docs/` or `id=api/`)
/// belongs to that value rather than closing the tag.
fn scan_attrs<'a>(raw: &'a str, mut on_attr: impl FnMut(&'a str, Option<&'a str>)) -> bool {
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut trailing_slash = false;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'/' {
            i += 1;
            if raw[i..].trim_ascii().is_empty() {
                trailing_slash = true;
                break;
            }
            continue;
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
    trailing_slash
}

fn get_attr(attrs: &str, wanted: &str) -> Option<String> {
    if attrs.is_empty() {
        return None;
    }
    let mut found = None;
    let _ = scan_attrs(attrs, |name, val| {
        if found.is_none() && name.eq_ignore_ascii_case(wanted) {
            found = Some(decode_attr_entities(val.unwrap_or("")).into_owned());
        }
    });
    found
}

/// Extracts `content` from a `<meta name="description" content="...">` tag in one attribute scan.
fn get_meta_description_content(attrs: &str) -> Option<String> {
    if attrs.is_empty() {
        return None;
    }
    let mut name_raw: Option<&str> = None;
    let mut content_raw: Option<&str> = None;
    let _ = scan_attrs(attrs, |name, val| {
        if name_raw.is_none() && name.eq_ignore_ascii_case("name") {
            name_raw = Some(val.unwrap_or(""));
        } else if content_raw.is_none() && name.eq_ignore_ascii_case("content") {
            content_raw = Some(val.unwrap_or(""));
        }
    });
    let name = name_raw?;
    let decoded_name = decode_attr_entities(name);
    if !decoded_name.trim().eq_ignore_ascii_case("description") {
        return None;
    }
    let content = content_raw?;
    Some(collapse_ws(&decode_attr_entities(content)))
}

#[inline]
fn has_ignore_attr(attrs: &str) -> bool {
    if attrs.is_empty() {
        return false;
    }
    let mut ignored = false;
    let _ = scan_attrs(attrs, |name, val| {
        let ignore_marker = (name.eq_ignore_ascii_case("data-pagefind-ignore")
            || name.eq_ignore_ascii_case("data-talonsearch-ignore"))
            && !val.is_some_and(|v| v.trim().eq_ignore_ascii_case("false"));
        let hidden_marker = name.eq_ignore_ascii_case("hidden")
            && !val.is_some_and(|v| v.trim().eq_ignore_ascii_case("until-found"));
        if ignore_marker || hidden_marker {
            ignored = true;
        }
    });
    ignored
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum NestedContainer {
    Template = 0,
    Ul = 1,
    Ol = 2,
    Menu = 3,
    Dl = 4,
    Table = 5,
    Select = 6,
    Datalist = 7,
    Ruby = 8,
}

impl NestedContainer {
    const COUNT: usize = 9;
}

struct SkipState {
    tag: TagName,
    depth: usize,
    /// Stack of `(container_kind, saved_depth)` for nested containers opened inside the skipped
    /// element so closing a nested container unwinds any unclosed inner elements back to the
    /// exact depth active when that container opened.
    container_depths: Vec<(NestedContainer, usize)>,
    /// Active count per [`NestedContainer`] currently on `container_depths`, so unmatched end
    /// tags skip scanning `container_depths` in O(1) and matched end tags truncate every entry
    /// scanned past (strictly O(1) amortized).
    container_counts: [usize; NestedContainer::COUNT],
    /// Stack of non-void elements opened inside a skipped `<p>` so their end tags (e.g.
    /// `</button>` inside `<p hidden><button>...</button>More</figure>`) do not trigger an
    /// ancestor end-tag implied close of `<p>`.
    open_in_p: Vec<TagName>,
}

#[derive(Default)]
struct SkipTag(Option<SkipState>);

impl SkipTag {
    const fn is_active(&self) -> bool {
        self.0.is_some()
    }

    fn active_tag(&self) -> Option<&[u8]> {
        self.0.as_ref().map(|s| s.tag.as_bytes())
    }

    /// Returns `true` if `text` should be skipped. Per HTML5 tree construction ("in head"),
    /// non-whitespace text implicitly closes an unclosed `<head>` so body text is not lost.
    fn skips_text(&mut self, text: &str) -> bool {
        if let Some(ref state) = self.0 {
            if state.tag.as_bytes() == b"head"
                && state.depth == 1
                && state.container_depths.is_empty()
                && !text.trim().is_empty()
            {
                self.0 = None;
                return false;
            }
            return true;
        }
        false
    }

    /// Consumes a tag while inside an ignored subtree. Returns `true` if the tag was swallowed by
    /// the ignored subtree, or `false` if an HTML5 optional-end-tag rule implicitly closed the
    /// ignored element so the caller must process `tag` normally.
    fn consume(&mut self, tag: &ParsedTag<'_>) -> bool {
        let Some(ref mut state) = self.0 else {
            return false;
        };
        let state_tag = state.tag.as_bytes();
        let tag_bytes = tag.name.as_bytes();

        // Track nested containers (e.g. `<ul>` inside `<li data-pagefind-ignore>`) with their
        // entry depth so inner unclosed items do not leak extra depth after the nested container
        // closes or prematurely trigger sibling/parent implied closures of the outer element.
        if let Some(container) = nested_container_tag(state_tag, tag_bytes) {
            if tag.is_end {
                if state.container_counts[container as usize] > 0 {
                    if let Some(idx) =
                        state.container_depths.iter().rposition(|&(c, _)| c == container)
                    {
                        state.depth = state.container_depths[idx].1;
                        for &(removed, _) in &state.container_depths[idx..] {
                            state.container_counts[removed as usize] -= 1;
                        }
                        state.container_depths.truncate(idx);
                        return true;
                    }
                }
            } else if !tag.self_closing && !is_void_tag(tag_bytes) {
                state.container_depths.push((container, state.depth));
                state.container_counts[container as usize] += 1;
                return true;
            }
        }

        // For a skipped `<p>` outside `<template>`, unwind inner elements opened inside `<p>`
        // before testing ancestor end-tag implied closure.
        if state_tag == b"p" && state.depth == 1 && state.container_depths.is_empty() && tag.is_end
        {
            if let Some(idx) = state.open_in_p.iter().rposition(|n| n.as_bytes() == tag_bytes) {
                state.open_in_p.truncate(idx);
                return true;
            }
        }

        // Handle HTML5 implied end tags when at depth 1 and outside any nested container.
        if state.depth == 1
            && state.container_depths.is_empty()
            && is_implied_close(state_tag, tag_bytes, tag.is_end)
        {
            self.0 = None;
            return false;
        }

        if state_tag == b"p"
            && state.depth == 1
            && state.container_depths.is_empty()
            && !tag.is_end
            && !tag.self_closing
            && !is_void_tag(tag_bytes)
            && tag_bytes != b"p"
        {
            if state.open_in_p.len() < 128 {
                state.open_in_p.push(tag.name.clone());
            }
            return true;
        }

        if tag_bytes == state_tag {
            if tag.is_end {
                let min_depth = state.container_depths.last().map_or(0, |&(_, d)| d);
                if state.depth > min_depth {
                    state.depth -= 1;
                    if state.depth == 0 {
                        self.0 = None;
                    }
                }
            } else if !tag.self_closing && !is_void_tag(tag_bytes) {
                state.depth += 1;
            }
        }
        true
    }

    fn enter(&mut self, tag: &ParsedTag<'_>) {
        if !tag.self_closing && !is_void_tag(tag.name.as_bytes()) {
            self.0 = Some(SkipState {
                tag: tag.name.clone(),
                depth: 1,
                container_depths: Vec::new(),
                container_counts: [0; NestedContainer::COUNT],
                open_in_p: Vec::new(),
            });
        }
    }
}

fn nested_container_tag(skipped: &[u8], tag: &[u8]) -> Option<NestedContainer> {
    if tag == b"template" && skipped != b"template" {
        return Some(NestedContainer::Template);
    }
    match skipped {
        b"li" => match tag {
            b"ul" => Some(NestedContainer::Ul),
            b"ol" => Some(NestedContainer::Ol),
            b"menu" => Some(NestedContainer::Menu),
            _ => None,
        },
        b"dt" | b"dd" if tag == b"dl" => Some(NestedContainer::Dl),
        b"colgroup" | b"thead" | b"tbody" | b"tfoot" | b"tr" | b"td" | b"th" if tag == b"table" => {
            Some(NestedContainer::Table)
        }
        b"option" => match tag {
            b"select" => Some(NestedContainer::Select),
            b"datalist" => Some(NestedContainer::Datalist),
            _ => None,
        },
        b"optgroup" if tag == b"select" => Some(NestedContainer::Select),
        b"rt" | b"rp" if tag == b"ruby" => Some(NestedContainer::Ruby),
        _ => None,
    }
}

fn is_implied_close(skipped: &[u8], tag: &[u8], is_end: bool) -> bool {
    match (skipped, is_end) {
        (b"head", false) => !matches!(
            tag,
            b"base"
                | b"basefont"
                | b"bgsound"
                | b"head"
                | b"link"
                | b"meta"
                | b"noscript"
                | b"script"
                | b"style"
                | b"template"
                | b"title"
        ),
        (b"head", true) => tag == b"html",
        (b"li", false) => tag == b"li",
        (b"li", true) => matches!(tag, b"ul" | b"ol" | b"menu"),
        (b"dt" | b"dd", false) => matches!(tag, b"dt" | b"dd"),
        (b"dt" | b"dd", true) => tag == b"dl",
        (b"option", false) => matches!(tag, b"option" | b"optgroup" | b"hr"),
        (b"option", true) => matches!(tag, b"select" | b"optgroup" | b"datalist"),
        (b"optgroup", false) => matches!(tag, b"optgroup" | b"hr"),
        (b"optgroup", true) => tag == b"select",
        (b"colgroup", false) => !matches!(tag, b"col" | b"template"),
        (b"thead" | b"tbody" | b"tfoot", false) => matches!(tag, b"thead" | b"tbody" | b"tfoot"),
        (b"colgroup" | b"thead" | b"tbody" | b"tfoot", true) => tag == b"table",
        (b"tr", false) => tag == b"tr",
        (b"tr", true) => matches!(tag, b"table" | b"tbody" | b"thead" | b"tfoot"),
        (b"td" | b"th", false) => matches!(tag, b"td" | b"th" | b"tr"),
        (b"td" | b"th", true) => matches!(tag, b"tr" | b"table" | b"tbody" | b"thead" | b"tfoot"),
        (b"rt" | b"rp", false) => matches!(tag, b"rt" | b"rp"),
        (b"rt" | b"rp", true) => tag == b"ruby",
        (b"p", false) => matches!(
            tag,
            b"address"
                | b"article"
                | b"aside"
                | b"blockquote"
                | b"details"
                | b"dialog"
                | b"div"
                | b"dl"
                | b"fieldset"
                | b"figcaption"
                | b"figure"
                | b"footer"
                | b"form"
                | b"h1"
                | b"h2"
                | b"h3"
                | b"h4"
                | b"h5"
                | b"h6"
                | b"header"
                | b"hgroup"
                | b"hr"
                | b"main"
                | b"menu"
                | b"nav"
                | b"ol"
                | b"p"
                | b"pre"
                | b"search"
                | b"section"
                | b"table"
                | b"ul"
        ),
        // HTML5 §13.1.2.4 / §13.2.6.4.7: an enclosing parent end tag closes an open `<p>` unless
        // the parent is `a`, `audio`, `del`, `ins`, `map`, `noscript`, or `video` (inline phrasing
        // tags like `a`/`del`/`ins` and stray inline closing tags stay excluded).
        (b"p", true) => {
            !is_inline_tag(tag) && !matches!(tag, b"p" | b"audio" | b"map" | b"noscript" | b"video")
        }
        _ => false,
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

/// Fused single-pass extractor for HTML `<title>`, `<meta name="description">`, and primary
/// content regions (`<main>`, else `<article>`(s), else `<body>`, else the full HTML document),
/// applying identical skipped-element, raw-text/RCDATA, and `data-*-ignore` subtree rules.
fn extract_html_meta_and_regions(html: &str) -> (String, String, Vec<&str>) {
    let mut cursor = HtmlCursor::new(html);
    let mut title = String::new();
    let mut description = String::new();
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
        let name = tag.name.as_bytes();
        // Always consume raw-text (`<script>`, `<style>`) and RCDATA (`<textarea>`, `<title>`)
        // to their closing tag, even inside an ignored subtree, so inner `<...>` (such as `</div>`
        // inside JS/CSS/textarea or `< b` in `<title>`) are never tokenized as HTML tags.
        if !tag.is_end && is_raw_text_tag(name) {
            let _ = cursor.consume_until_close(name);
            continue;
        }
        if !tag.is_end && is_rcdata_tag(name) {
            let raw = cursor.consume_until_close(name);
            if name == b"title"
                && title.is_empty()
                && !skip.is_active()
                && !has_ignore_attr(tag.attrs)
            {
                title = collapse_ws(&decode_html_entities(raw));
            }
            continue;
        }
        if skip.consume(&tag) {
            continue;
        }
        if !tag.is_end && (is_always_skipped_tag(name) || has_ignore_attr(tag.attrs)) {
            skip.enter(&tag);
            continue;
        }

        match name {
            b"meta" if !tag.is_end && description.is_empty() => {
                if let Some(content) = get_meta_description_content(tag.attrs) {
                    description = content;
                }
            }
            b"main" if main_range.is_none() => {
                if let Some(r) = track_region(&tag, tag_start, cursor.pos, &mut active_main) {
                    main_range = Some(r);
                }
            }
            b"article" => {
                if let Some(r) = track_region(&tag, tag_start, cursor.pos, &mut active_article) {
                    article_ranges.push(r);
                }
            }
            b"body" if body_range.is_none() => {
                if let Some(r) = track_region(&tag, tag_start, cursor.pos, &mut active_body) {
                    body_range = Some(r);
                }
            }
            _ => {}
        }
    }

    let regions = if let Some((start, end)) = main_range {
        vec![&html[start..end]]
    } else if let Some((start, _)) = active_main {
        vec![&html[start..]]
    } else {
        if let Some((start, _)) = active_article {
            article_ranges.push((start, html.len()));
        }
        if !article_ranges.is_empty() {
            article_ranges.into_iter().map(|(s, e)| &html[s..e]).collect()
        } else if let Some((start, end)) = body_range {
            vec![&html[start..end]]
        } else if let Some((start, _)) = active_body {
            vec![&html[start..]]
        } else {
            vec![html]
        }
    };

    (title, description, regions)
}

/// Lightweight scan for the first visible `<h1>` inside `regions` when `<title>` is absent,
/// so the page title is known up front and sections can stream in O(1) memory.
fn find_first_html_h1(regions: &[&str]) -> String {
    for region in regions {
        let mut cursor = HtmlCursor::new(region);
        let mut skip = SkipTag::default();
        let mut in_h1 = false;
        let mut text = String::new();

        while let Some(tok) = cursor.next_token() {
            match tok {
                HtmlToken::Text(raw) => {
                    if !skip.skips_text(raw) && in_h1 {
                        text.push_str(&decode_html_entities(raw));
                    }
                }
                HtmlToken::Tag(tag, _) => {
                    let name = tag.name.as_bytes();
                    if !tag.is_end && (is_raw_text_tag(name) || is_rcdata_tag(name)) {
                        let raw = cursor.consume_until_close(name);
                        if in_h1 && !skip.is_active() {
                            if name == b"textarea" && !has_ignore_attr(tag.attrs) {
                                push_word_sep(&mut text);
                                text.push_str(&decode_html_entities(raw));
                                push_word_sep(&mut text);
                            } else if !is_inline_tag(name) {
                                push_word_sep(&mut text);
                            }
                        }
                        continue;
                    }
                    if skip.consume(&tag) {
                        continue;
                    }
                    if !tag.is_end
                        && (is_always_skipped_tag(name)
                            || name == b"head"
                            || has_ignore_attr(tag.attrs))
                    {
                        if in_h1 && !is_inline_tag(name) {
                            push_word_sep(&mut text);
                        }
                        skip.enter(&tag);
                        continue;
                    }
                    if name == b"h1" {
                        if !tag.is_end && !tag.self_closing && !in_h1 {
                            in_h1 = true;
                            text.clear();
                        } else if tag.is_end && in_h1 {
                            in_h1 = false;
                            let clean = collapse_ws(&text);
                            if !clean.is_empty() {
                                return clean;
                            }
                        }
                    } else if in_h1 && !is_inline_tag(name) {
                        push_word_sep(&mut text);
                    }
                }
            }
        }
        if in_h1 {
            let clean = collapse_ws(&text);
            if !clean.is_empty() {
                return clean;
            }
        }
    }
    String::new()
}

fn stream_html_docs(
    html: &str,
    page_url: &str,
    fallback_title: &str,
    split_sections: bool,
    on_doc: &mut impl FnMut(SiteDoc) -> io::Result<()>,
) -> io::Result<()> {
    let (meta_title, meta_description, regions) = extract_html_meta_and_regions(html);

    let page_title = if meta_title.is_empty() {
        let h1 = find_first_html_h1(&regions);
        if h1.is_empty() {
            fallback_title.to_owned()
        } else {
            h1
        }
    } else {
        meta_title
    };

    let mut emitter =
        PageEmitter::new(page_url, &page_title, &meta_description, split_sections, on_doc);
    let mut current = SectionDraft::default();

    for (idx, region) in regions.into_iter().enumerate() {
        if idx > 0 {
            current.push_body_sep();
            push_code_sep(&mut current.code);
        }
        parse_html_region(region, split_sections, &mut current, &mut emitter)?;
    }
    emitter.finish(current)
}

#[cfg(test)]
fn extract_html(
    html: &str,
    page_url: &str,
    fallback_title: &str,
    split_sections: bool,
) -> Vec<SiteDoc> {
    let mut docs = Vec::new();
    stream_html_docs(html, page_url, fallback_title, split_sections, &mut |doc| {
        docs.push(doc);
        Ok(())
    })
    .unwrap();
    docs
}

struct ActiveHeading {
    level: u8,
    anchor: Option<String>,
    text: String,
}

fn parse_html_region<F: FnMut(SiteDoc) -> io::Result<()>>(
    region: &str,
    split_sections: bool,
    current: &mut SectionDraft,
    emitter: &mut PageEmitter<'_, F>,
) -> io::Result<()> {
    let mut cursor = HtmlCursor::new(region);
    let mut skip = SkipTag::default();
    let mut code_depth = 0usize;
    let mut heading: Option<ActiveHeading> = None;

    while let Some(tok) = cursor.next_token() {
        match tok {
            HtmlToken::Text(raw_text) => {
                if skip.skips_text(raw_text) {
                    continue;
                }
                let decoded = decode_html_entities(raw_text);
                if let Some(ref mut h) = heading {
                    h.text.push_str(&decoded);
                } else if code_depth > 0 {
                    current.code.push_str(&decoded);
                } else {
                    current.push_body(&decoded);
                }
            }
            HtmlToken::Tag(tag, _) => {
                let name = tag.name.as_bytes();
                if !tag.is_end && is_raw_text_tag(name) {
                    let _ = cursor.consume_until_close(name);
                    if !skip.is_active() && !is_inline_tag(name) {
                        if let Some(ref mut h) = heading {
                            push_word_sep(&mut h.text);
                        } else if code_depth == 0 {
                            current.push_body_sep();
                        }
                    }
                    continue;
                }
                if !tag.is_end && is_rcdata_tag(name) {
                    let raw = cursor.consume_until_close(name);
                    if !skip.is_active() {
                        if name == b"textarea" && !has_ignore_attr(tag.attrs) {
                            let decoded = decode_html_entities(raw);
                            if let Some(ref mut h) = heading {
                                push_word_sep(&mut h.text);
                                h.text.push_str(&decoded);
                                push_word_sep(&mut h.text);
                            } else if code_depth > 0 {
                                current.code.push_str(&decoded);
                            } else {
                                current.push_body_sep();
                                current.push_body(&decoded);
                                current.push_body_sep();
                            }
                        } else if !is_inline_tag(name) {
                            if let Some(ref mut h) = heading {
                                push_word_sep(&mut h.text);
                            } else if code_depth == 0 {
                                current.push_body_sep();
                            }
                        }
                    }
                    continue;
                }
                if skip.consume(&tag) {
                    continue;
                }
                if !tag.is_end
                    && (is_always_skipped_tag(name)
                        || name == b"head"
                        || has_ignore_attr(tag.attrs))
                {
                    if !is_inline_tag(name) {
                        if let Some(ref mut h) = heading {
                            push_word_sep(&mut h.text);
                        } else if code_depth == 0 {
                            current.push_body_sep();
                        }
                    }
                    skip.enter(&tag);
                    continue;
                }

                // Headings (`<h1>`, `<h2>`, `<h3>`).
                let h_level = match name {
                    b"h1" => Some(1),
                    b"h2" => Some(2),
                    b"h3" => Some(3),
                    _ => None,
                };
                if let Some(level) = h_level {
                    if !tag.is_end && !tag.self_closing && heading.is_none() {
                        let anchor = if split_sections && (level == 2 || level == 3) {
                            get_attr(tag.attrs, "id")
                                .map(|id| id.trim().to_owned())
                                .filter(|id| !id.is_empty())
                        } else {
                            None
                        };
                        heading = Some(ActiveHeading { level, anchor, text: String::new() });
                        continue;
                    } else if tag.is_end {
                        if let Some(finished) = heading.take_if(|h| h.level == level) {
                            let clean = collapse_ws(&finished.text);
                            if let Some(anchor) = finished.anchor {
                                if !clean.is_empty() {
                                    emitter.emit_draft(std::mem::take(current), true)?;
                                    current.anchor = Some(SectionAnchor::RawHtml(anchor));
                                    current.section = clean;
                                    continue;
                                }
                            }
                            if !clean.is_empty() {
                                current.push_body_sep();
                                current.push_body(&clean);
                                current.push_body_sep();
                            }
                            continue;
                        }
                    }
                }

                // Inside a heading, keep inline `<code>` text as part of the heading text.
                if let Some(ref mut h) = heading {
                    if !is_inline_tag(name) {
                        push_word_sep(&mut h.text);
                    }
                    continue;
                }

                // Code blocks and inline code.
                if matches!(name, b"pre" | b"code") {
                    if !tag.is_end && !tag.self_closing {
                        if code_depth == 0 {
                            current.push_body_sep();
                            push_code_sep(&mut current.code);
                        }
                        code_depth += 1;
                    } else if tag.is_end && code_depth > 0 {
                        code_depth -= 1;
                        if code_depth == 0 {
                            current.push_body_sep();
                        }
                    }
                    continue;
                }

                if code_depth > 0 {
                    if name == b"br" {
                        current.code.push('\n');
                    }
                } else if !is_inline_tag(name) {
                    current.push_body_sep();
                }
            }
        }
    }

    // Flush any unclosed heading at EOF cleanly.
    if let Some(finished) = heading.take() {
        let clean = collapse_ws(&finished.text);
        if !clean.is_empty() {
            current.push_body_sep();
            current.push_body(&clean);
        }
    }
    Ok(())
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

#[inline]
const fn is_ascii_char_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}

const fn build_ascii_ws_table() -> [bool; 256] {
    let mut t = [false; 256];
    t[b' ' as usize] = true;
    t[b'\t' as usize] = true;
    t[b'\n' as usize] = true;
    t[b'\x0b' as usize] = true;
    t[b'\x0c' as usize] = true;
    t[b'\r' as usize] = true;
    t
}

static ASCII_WS_TABLE: [bool; 256] = build_ascii_ws_table();

/// SWAR has-zero byte mask: bit `0x80` of each zero byte in `x` (plus possible borrow false
/// positives in the following byte). Never misses a true zero byte.
#[inline]
const fn swar_has_zero_mask(x: u64) -> u64 {
    x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080
}

/// SWAR byte-mask of bytes equal to `0x20` in `w` (bit `0x80` of each matching byte). Never
/// misses a true space; a borrow false positive only ever falls back to the scalar loop.
#[inline]
const fn swar_eq_space_mask(w: u64) -> u64 {
    swar_has_zero_mask(w ^ 0x2020_2020_2020_2020)
}

/// `true` when `bytes` is already collapsed: printable ASCII (`0x21..=0x7F`) joined by single
/// spaces, with no leading or trailing space. SWAR over 8-byte words rejects non-ASCII (high
/// bit), controls (`(b & 0xE0) == 0`), and double spaces; the tail is checked scalar.
fn chunk_is_clean(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return true;
    }
    if bytes[0] == b' ' || bytes[bytes.len() - 1] == b' ' {
        return false;
    }
    let (words, tail) = bytes.as_chunks::<8>();
    let mut prev_space = false;
    for c in words {
        let w = u64::from_le_bytes(*c);
        if w & 0x8080_8080_8080_8080 != 0 {
            return false;
        }
        let x = w & 0xE0E0_E0E0_E0E0_E0E0;
        if x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080 != 0 {
            return false;
        }
        let spaces = swar_eq_space_mask(w);
        if spaces & (spaces << 8) != 0 || (prev_space && c[0] == b' ') {
            return false;
        }
        prev_space = c[7] == b' ';
    }
    for &b in tail {
        if b == b' ' {
            if prev_space {
                return false;
            }
            prev_space = true;
        } else if (0x21..=0x7F).contains(&b) {
            prev_space = false;
        } else {
            return false;
        }
    }
    true
}

/// Fast path for [`append_collapsed_ws`]: when `s` is already collapsed, append it with one
/// `push_str` instead of the per-byte scalar loop. Returns `false` without writing anything
/// when `s` needs collapsing.
fn append_collapsed_ws_clean(out: &mut String, pending_ws: &mut bool, s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    if !chunk_is_clean(s.as_bytes()) {
        return false;
    }
    if *pending_ws {
        out.push(' ');
        *pending_ws = false;
    }
    out.push_str(s);
    true
}

/// Appends `s` into `out`, collapsing all Unicode whitespace runs (`char::is_whitespace`) into a
/// single ASCII space and omitting leading/trailing whitespace across chunks via `pending_ws`.
fn append_collapsed_ws(out: &mut String, pending_ws: &mut bool, s: &str) {
    if append_collapsed_ws_clean(out, pending_ws, s) {
        return;
    }
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            if ASCII_WS_TABLE[usize::from(b)] {
                if !out.is_empty() {
                    *pending_ws = true;
                }
                i += 1;
                while i < bytes.len() && ASCII_WS_TABLE[usize::from(bytes[i])] {
                    i += 1;
                }
                continue;
            }
            let run_start = i;
            i += 1;
            while i < bytes.len() && bytes[i] < 0x80 && !ASCII_WS_TABLE[usize::from(bytes[i])] {
                i += 1;
            }
            if *pending_ws {
                out.push(' ');
                *pending_ws = false;
            }
            out.push_str(&s[run_start..i]);
        } else {
            let Some(ch) = s[i..].chars().next() else {
                break;
            };
            let ch_len = ch.len_utf8();
            if ch.is_whitespace() {
                if !out.is_empty() {
                    *pending_ws = true;
                }
            } else {
                if *pending_ws {
                    out.push(' ');
                    *pending_ws = false;
                }
                out.push_str(&s[i..i + ch_len]);
            }
            i += ch_len;
        }
    }
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_ws = false;
    append_collapsed_ws(&mut out, &mut pending_ws, s);
    out
}

fn clean_code(mut s: String) -> String {
    let trimmed = s.trim_matches(|c| c == '\n' || c == '\r');
    if trimmed.trim().is_empty() {
        return String::new();
    }
    if memchr::memchr(b'\r', trimmed.as_bytes()).is_none() {
        if !s.starts_with(['\n', '\r']) {
            let end = s.trim_end_matches(['\n', '\r']).len();
            s.truncate(end);
            return s;
        }
        return trimmed.to_owned();
    }
    trimmed.replace("\r\n", "\n").replace('\r', "\n")
}

// ---------------------------------------------------------------------------
// Markdown extraction
// ---------------------------------------------------------------------------

const fn is_known_html_tag(name: &[u8]) -> bool {
    matches!(
        name,
        b"a" | b"abbr"
            | b"acronym"
            | b"address"
            | b"area"
            | b"article"
            | b"aside"
            | b"audio"
            | b"b"
            | b"base"
            | b"bdi"
            | b"bdo"
            | b"big"
            | b"blockquote"
            | b"body"
            | b"br"
            | b"button"
            | b"canvas"
            | b"caption"
            | b"center"
            | b"cite"
            | b"code"
            | b"col"
            | b"colgroup"
            | b"data"
            | b"datalist"
            | b"dd"
            | b"del"
            | b"details"
            | b"dfn"
            | b"dialog"
            | b"div"
            | b"dl"
            | b"dt"
            | b"em"
            | b"embed"
            | b"fieldset"
            | b"figcaption"
            | b"figure"
            | b"font"
            | b"footer"
            | b"form"
            | b"h1"
            | b"h2"
            | b"h3"
            | b"h4"
            | b"h5"
            | b"h6"
            | b"head"
            | b"header"
            | b"hgroup"
            | b"hr"
            | b"html"
            | b"i"
            | b"iframe"
            | b"img"
            | b"input"
            | b"ins"
            | b"kbd"
            | b"label"
            | b"legend"
            | b"li"
            | b"link"
            | b"main"
            | b"map"
            | b"mark"
            | b"math"
            | b"menu"
            | b"meta"
            | b"meter"
            | b"nav"
            | b"nobr"
            | b"noscript"
            | b"object"
            | b"ol"
            | b"optgroup"
            | b"option"
            | b"output"
            | b"p"
            | b"param"
            | b"picture"
            | b"pre"
            | b"progress"
            | b"q"
            | b"rp"
            | b"rt"
            | b"ruby"
            | b"s"
            | b"samp"
            | b"script"
            | b"search"
            | b"section"
            | b"select"
            | b"slot"
            | b"small"
            | b"source"
            | b"span"
            | b"strike"
            | b"strong"
            | b"style"
            | b"sub"
            | b"summary"
            | b"sup"
            | b"svg"
            | b"table"
            | b"tbody"
            | b"td"
            | b"template"
            | b"textarea"
            | b"tfoot"
            | b"th"
            | b"thead"
            | b"time"
            | b"title"
            | b"tr"
            | b"track"
            | b"tt"
            | b"u"
            | b"ul"
            | b"var"
            | b"video"
            | b"wbr"
    )
}

fn is_md_html_tag_meta(name: &[u8], is_end: bool, has_attrs: bool) -> bool {
    if !name.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-') {
        return false;
    }
    if is_known_html_tag(name) {
        return true;
    }
    // Custom elements (`<my-callout data-pagefind-ignore>...</my-callout>`): require either a
    // closing tag or attributes on the opening tag so CLI placeholders like `<site-dir>` stay
    // literal text.
    name.contains(&b'-') && name.last() != Some(&b'-') && (is_end || has_attrs)
}

/// Maximum fallback literal bytes buffered for an unclosed multiline HTML opening tag in
/// Markdown prose. Complete tags of arbitrary size (including > 16 KiB inline `style` attributes)
/// still stream-classify their tag name and ignore attributes in O(1) memory without dumping raw
/// attribute text or exposing ignored subtrees.
const MAX_PENDING_MD_TAG_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AttrScanState {
    Space,
    Name,
    AfterName,
    AfterEq,
    UnquotedVal,
    QuotedVal(u8),
}

enum PendingStep {
    Closed(usize),
    Incomplete,
    Invalid,
}

/// Streaming O(1)-memory HTML tag scanner used for both single-line and multiline HTML tags in
/// Markdown prose. Tracks tag name, presence of attributes, ignore/hidden markers, and trailing
/// self-closing `/` outside attribute values without buffering unbounded attribute payloads.
struct PendingMdTag {
    name: TagName,
    is_end: bool,
    has_attrs: bool,
    has_ignore: bool,
    trailing_slash: bool,
    state: AttrScanState,
    attr_name: [u8; 32],
    attr_name_len: usize,
    attr_name_overflow: bool,
    attr_val: [u8; 32],
    attr_val_len: usize,
    attr_val_overflow: bool,
    raw_prefix: String,
    overflowed: bool,
}

impl PendingMdTag {
    fn new(name: TagName, is_end: bool) -> Self {
        Self {
            name,
            is_end,
            has_attrs: false,
            has_ignore: false,
            trailing_slash: false,
            state: AttrScanState::Space,
            attr_name: [0; 32],
            attr_name_len: 0,
            attr_name_overflow: false,
            attr_val: [0; 32],
            attr_val_len: 0,
            attr_val_overflow: false,
            raw_prefix: String::new(),
            overflowed: false,
        }
    }

    fn push_raw_prefix(&mut self, chunk: &str, prepend_newline: bool) {
        if self.overflowed {
            return;
        }
        let added = chunk.len() + usize::from(prepend_newline);
        if self.raw_prefix.len().saturating_add(added) > MAX_PENDING_MD_TAG_BYTES {
            self.raw_prefix.clear();
            self.overflowed = true;
            return;
        }
        if prepend_newline {
            self.raw_prefix.push('\n');
        }
        self.raw_prefix.push_str(chunk);
    }

    fn push_attr_name(&mut self, b: u8) {
        if self.attr_name_len < self.attr_name.len() {
            self.attr_name[self.attr_name_len] = b.to_ascii_lowercase();
            self.attr_name_len += 1;
        } else {
            self.attr_name_overflow = true;
        }
    }

    fn push_attr_val(&mut self, b: u8) {
        if self.attr_val_len == 0 && b.is_ascii_whitespace() {
            return;
        }
        if self.attr_val_len < self.attr_val.len() {
            self.attr_val[self.attr_val_len] = b;
            self.attr_val_len += 1;
        } else {
            self.attr_val_overflow = true;
        }
    }

    fn finish_attr(&mut self, has_val: bool) {
        if !self.attr_name_overflow && self.attr_name_len > 0 {
            let aname = &self.attr_name[..self.attr_name_len];
            let trimmed_val = if has_val && !self.attr_val_overflow {
                Some(self.attr_val[..self.attr_val_len].trim_ascii_end())
            } else {
                None
            };
            let ignore_marker = (aname == b"data-pagefind-ignore"
                || aname == b"data-talonsearch-ignore")
                && !trimmed_val.is_some_and(|v| v.eq_ignore_ascii_case(b"false"));
            let hidden_marker = aname == b"hidden"
                && !trimmed_val.is_some_and(|v| v.eq_ignore_ascii_case(b"until-found"));
            if ignore_marker || hidden_marker {
                self.has_ignore = true;
            }
        }
        self.attr_name_len = 0;
        self.attr_name_overflow = false;
        self.attr_val_len = 0;
        self.attr_val_overflow = false;
    }

    fn feed_newline(&mut self) {
        match self.state {
            AttrScanState::Name => self.state = AttrScanState::AfterName,
            AttrScanState::UnquotedVal => {
                self.finish_attr(true);
                self.state = AttrScanState::Space;
            }
            AttrScanState::QuotedVal(_) => self.push_attr_val(b'\n'),
            AttrScanState::Space | AttrScanState::AfterName | AttrScanState::AfterEq => {}
        }
    }

    /// Takes in more of the tag. Once a tag that does not end has passed another inside its quotes,
    /// `trust_quotes` is false and no tag goes past the next `<`, as each would be read to the same place.
    fn feed(&mut self, slice: &[u8], trust_quotes: &mut bool) -> PendingStep {
        let mut passed_a_tag = false;
        for (idx, &b) in slice.iter().enumerate() {
            if let AttrScanState::QuotedVal(q) = self.state {
                if b == b'<' {
                    if !*trust_quotes {
                        return PendingStep::Invalid;
                    }
                    passed_a_tag = true;
                }
                if b == q {
                    self.finish_attr(true);
                    self.state = AttrScanState::Space;
                } else {
                    self.push_attr_val(b);
                }
                continue;
            }
            if b == b'<' {
                *trust_quotes &= !passed_a_tag;
                return PendingStep::Invalid;
            }
            if b == b'>' {
                match self.state {
                    AttrScanState::Name | AttrScanState::AfterName => self.finish_attr(false),
                    AttrScanState::AfterEq | AttrScanState::UnquotedVal => self.finish_attr(true),
                    AttrScanState::Space | AttrScanState::QuotedVal(_) => {}
                }
                return PendingStep::Closed(idx);
            }
            match self.state {
                AttrScanState::Space => {
                    if b.is_ascii_whitespace() {
                    } else if b == b'/' {
                        self.trailing_slash = true;
                    } else {
                        self.has_attrs = true;
                        self.trailing_slash = false;
                        self.push_attr_name(b);
                        self.state = AttrScanState::Name;
                    }
                }
                AttrScanState::Name => {
                    if b.is_ascii_whitespace() {
                        self.state = AttrScanState::AfterName;
                    } else if b == b'=' {
                        self.state = AttrScanState::AfterEq;
                    } else if b == b'/' {
                        self.finish_attr(false);
                        self.trailing_slash = true;
                        self.state = AttrScanState::Space;
                    } else {
                        self.push_attr_name(b);
                    }
                }
                AttrScanState::AfterName => {
                    if b.is_ascii_whitespace() {
                    } else if b == b'=' {
                        self.state = AttrScanState::AfterEq;
                    } else if b == b'/' {
                        self.finish_attr(false);
                        self.trailing_slash = true;
                        self.state = AttrScanState::Space;
                    } else {
                        self.finish_attr(false);
                        self.has_attrs = true;
                        self.trailing_slash = false;
                        self.push_attr_name(b);
                        self.state = AttrScanState::Name;
                    }
                }
                AttrScanState::AfterEq => {
                    if b.is_ascii_whitespace() {
                    } else if b == b'"' || b == b'\'' {
                        self.state = AttrScanState::QuotedVal(b);
                    } else {
                        self.push_attr_val(b);
                        self.state = AttrScanState::UnquotedVal;
                    }
                }
                AttrScanState::UnquotedVal => {
                    if b.is_ascii_whitespace() {
                        self.finish_attr(true);
                        self.state = AttrScanState::Space;
                    } else {
                        self.push_attr_val(b);
                    }
                }
                AttrScanState::QuotedVal(_) => unreachable!(),
            }
        }
        PendingStep::Incomplete
    }
}

fn is_valid_md_tag_name_raw(raw: &[u8]) -> bool {
    if raw.is_empty() || !raw[0].is_ascii_alphabetic() {
        return false;
    }
    if !raw.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-') {
        return false;
    }
    if raw.contains(&b'-') {
        return raw.last() != Some(&b'-');
    }
    if raw.len() > 16 {
        return false;
    }
    let mut lower = [0u8; 16];
    for (dst, &src) in lower.iter_mut().zip(raw) {
        *dst = src.to_ascii_lowercase();
    }
    is_known_html_tag(&lower[..raw.len()])
}

/// Sparse O(N) index enabling O(log M) bare-destination and O(1) delimiter-bound lookups in
/// [`parse_inline_link_tail`] while allocating memory proportional only to actual `](` link
/// candidates (zero bytes when no `](` occurs in `bytes`), so pathological inputs like
/// `[a]([b](((x))` repeated 100k times stay strictly O(N) and large prose paragraphs without links
/// never allocate a dense per-byte table.
#[derive(Default)]
struct InlineTailIndex {
    /// Strictly ascending byte offsets `k` immediately after `](` (plus optional spaces/tabs)
    /// where a bare link destination could begin.
    candidates: Vec<u32>,
    /// Parallel to `candidates`: the byte offset where a valid CommonMark bare link destination
    /// starting at `candidates[r]` ends (first unmatched `)` or run-ending space/tab with balanced
    /// parentheses), or `u32::MAX` if invalid.
    bare_dest_end: Vec<u32>,
    /// Reusable scratch structures for linear-time bare-destination resolution.
    head_at_depth: FxHashMap<i32, u32>,
    next_at_depth: Vec<u32>,
    last_rparen: usize,
    last_gt: Option<usize>,
    last_dquote: Option<usize>,
    last_squote: Option<usize>,
}

impl InlineTailIndex {
    fn try_build(bytes: &[u8]) -> Option<Self> {
        let mut idx = Self::default();
        idx.build_into(bytes).then_some(idx)
    }

    fn build_into(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() >= u32::MAX as usize {
            return false;
        }
        let Some(first_open) = find_bytes(bytes, b"](") else {
            return false;
        };
        let Some(last_rparen) =
            memchr::memrchr(b')', &bytes[first_open + 1..]).map(|off| first_open + 1 + off)
        else {
            return false;
        };

        self.candidates.clear();
        self.last_rparen = last_rparen;
        self.last_gt =
            memchr::memrchr(b'>', &bytes[first_open..last_rparen]).map(|off| first_open + off);
        self.last_dquote =
            memchr::memrchr(b'"', &bytes[first_open..last_rparen]).map(|off| first_open + off);
        self.last_squote =
            memchr::memrchr(b'\'', &bytes[first_open..last_rparen]).map(|off| first_open + off);
        let mut i = first_open;
        while i < last_rparen {
            let Some(off) = memchr::memchr(b']', &bytes[i..last_rparen]) else { break };
            i += off;
            if bytes.get(i + 1) == Some(&b'(') {
                let mut k = i + 2;
                while k < last_rparen && matches!(bytes[k], b' ' | b'\t') {
                    k += 1;
                }
                if k < last_rparen
                    && !matches!(bytes[k], b')' | b'<' | b' ' | b'\t' | 0..=0x1f | 0x7f)
                {
                    if let Ok(k_u32) = u32::try_from(k) {
                        self.candidates.push(k_u32);
                    }
                }
            }
            i += 1;
        }

        // Resolve every bare-destination candidate in one linear forward pass across only the
        // non-whitespace/non-control runs that contain at least one candidate, using an intrusive
        // linked list per paren depth so total memory stays O(candidates.len()).
        self.bare_dest_end.clear();
        self.bare_dest_end.resize(self.candidates.len(), u32::MAX);
        if self.candidates.len() == 1 {
            // One candidate (the common case): resolve it with a direct depth scan,
            // matching the linked-list resolution below for a lone depth-0 candidate.
            let start = self.candidates[0] as usize;
            let mut depth = 0i32;
            let mut pos = start;
            while pos < bytes.len() {
                let c = bytes[pos];
                if matches!(c, b' ' | b'\t' | 0..=0x1f | 0x7f) {
                    if depth == 0 && matches!(c, b' ' | b'\t') {
                        if let Ok(end_u32) = u32::try_from(pos) {
                            self.bare_dest_end[0] = end_u32;
                        }
                    }
                    break;
                }
                if c == b'\\' && pos + 1 < bytes.len() && bytes[pos + 1].is_ascii_punctuation() {
                    pos += 2;
                    continue;
                }
                if c == b'(' {
                    depth += 1;
                } else if c == b')' {
                    if depth == 0 {
                        if let Ok(end_u32) = u32::try_from(pos) {
                            self.bare_dest_end[0] = end_u32;
                        }
                        break;
                    }
                    depth -= 1;
                }
                pos += 1;
            }
        } else if !self.candidates.is_empty() {
            self.next_at_depth.clear();
            self.next_at_depth.resize(self.candidates.len(), u32::MAX);
            let mut cand_idx = 0usize;
            while cand_idx < self.candidates.len() {
                let mut pos = self.candidates[cand_idx] as usize;
                let mut depth = 0i32;
                self.head_at_depth.clear();
                while pos < bytes.len() {
                    let c = bytes[pos];
                    if matches!(c, b' ' | b'\t' | 0..=0x1f | 0x7f) {
                        break;
                    }
                    if cand_idx < self.candidates.len() && pos == self.candidates[cand_idx] as usize
                    {
                        if let Ok(rank) = u32::try_from(cand_idx) {
                            let prev = self.head_at_depth.insert(depth, rank).unwrap_or(u32::MAX);
                            self.next_at_depth[cand_idx] = prev;
                        }
                        cand_idx += 1;
                    }
                    if c == b'\\' && pos + 1 < bytes.len() && bytes[pos + 1].is_ascii_punctuation()
                    {
                        pos += 2;
                        continue;
                    }
                    if c == b'(' {
                        depth += 1;
                    } else if c == b')' {
                        if let Some(mut rank) = self.head_at_depth.remove(&depth) {
                            if let Ok(pos_u32) = u32::try_from(pos) {
                                while rank != u32::MAX {
                                    self.bare_dest_end[rank as usize] = pos_u32;
                                    rank = self.next_at_depth[rank as usize];
                                }
                            }
                        }
                        depth -= 1;
                    }
                    pos += 1;
                }
                let run_end = pos;
                if bytes.get(run_end).is_some_and(|&c| c == b' ' || c == b'\t') {
                    if let Some(mut rank) = self.head_at_depth.remove(&depth) {
                        if let Ok(end_u32) = u32::try_from(run_end) {
                            while rank != u32::MAX {
                                self.bare_dest_end[rank as usize] = end_u32;
                                rank = self.next_at_depth[rank as usize];
                            }
                        }
                    }
                }
            }
        }

        true
    }

    fn bare_dest_end_at(&self, pos: usize) -> Option<usize> {
        let key = u32::try_from(pos).ok()?;
        let rank = self.candidates.binary_search(&key).ok()?;
        let end = self.bare_dest_end[rank];
        (end != u32::MAX).then_some(end as usize)
    }
}

/// Parses a valid CommonMark inline link tail `( [ws] dest [ws title] [ws] )` starting at
/// `open_paren` (`bytes[open_paren] == b'('`), returning the byte index immediately after the
/// closing `)` if valid. Uses [`InlineTailIndex`] for O(log M) bare-destination resolution so both
/// [`MdHtmlFilter`] and [`precompute_inline_pairs`] stay strictly O(N).
fn parse_inline_link_tail(
    bytes: &[u8],
    open_paren: usize,
    index: &InlineTailIndex,
) -> Option<usize> {
    if open_paren >= index.last_rparen {
        return None;
    }
    let mut i = open_paren + 1;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if bytes.get(i) == Some(&b')') {
        return Some(i + 1);
    }

    // Destination: either `<...>` or bare non-whitespace with balanced parentheses.
    if bytes.get(i) == Some(&b'<') {
        if index.last_gt.is_none_or(|gt| i >= gt) {
            return None;
        }
        i += 1;
        let mut closed = false;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if i + 1 < bytes.len() => i += 2,
                b'<' | 0..=0x1f | 0x7f => return None,
                b'>' => {
                    i += 1;
                    closed = true;
                    break;
                }
                _ => i += 1,
            }
        }
        if !closed {
            return None;
        }
    } else {
        let end = index.bare_dest_end_at(i)?;
        if end <= i {
            return None;
        }
        i = end;
    }

    let ws_start = i;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if bytes.get(i) == Some(&b')') {
        return Some(i + 1);
    }
    if i == ws_start {
        return None;
    }

    // Optional link title: `"..."`, `'...'`, or `(...)`.
    let open_title = *bytes.get(i)?;
    let (close_title, has_later_close) = match open_title {
        b'"' => (b'"', index.last_dquote.is_some_and(|p| i < p)),
        b'\'' => (b'\'', index.last_squote.is_some_and(|p| i < p)),
        b'(' => (b')', i < index.last_rparen),
        _ => return None,
    };
    if !has_later_close {
        return None;
    }
    i += 1;
    let mut title_closed = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if open_title == b'(' && b == b'(' {
            return None;
        }
        if b == close_title {
            i += 1;
            title_closed = true;
            break;
        }
        i += 1;
    }
    if !title_closed {
        return None;
    }

    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    (bytes.get(i) == Some(&b')')).then_some(i + 1)
}

/// Normalizes `raw` (whitespace-collapsed + lowercased) into `buf`, matching
/// `normalize_link_label` (`collapse_ws(raw).to_lowercase()`) identically for both ASCII (zero
/// extra allocations) and context-sensitive Unicode casing such as Greek word-final sigma (`Σ` ->
/// `ς`).
fn normalize_link_label_into(raw: &str, buf: &mut String) {
    buf.clear();
    let mut pending_ws = false;
    if raw.is_ascii() {
        let bytes = raw.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if is_ascii_char_ws(b) {
                if !buf.is_empty() {
                    pending_ws = true;
                }
                i += 1;
                while i < bytes.len() && is_ascii_char_ws(bytes[i]) {
                    i += 1;
                }
                continue;
            }
            if pending_ws {
                buf.push(' ');
                pending_ws = false;
            }
            buf.push(char::from(b.to_ascii_lowercase()));
            i += 1;
        }
    } else {
        append_collapsed_ws(buf, &mut pending_ws, raw);
        *buf = buf.to_lowercase();
    }
}

/// Checks whether `raw` (a byte slice inside `[...]`) is a valid bounded CommonMark reference
/// label (`<= MAX_LINK_LABEL_CHARS` chars, no unescaped `[`/`]`) defined in `link_defs`.
fn matches_defined_ref_label_buf(
    raw: &str,
    link_defs: &FxHashSet<String>,
    buf: &mut String,
) -> bool {
    if link_defs.is_empty() || raw.is_empty() {
        return false;
    }
    let mut count = 0usize;
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        count += 1;
        if count > MAX_LINK_LABEL_CHARS {
            return false;
        }
        if ch == '\\' {
            if chars.next().is_some() {
                count += 1;
                if count > MAX_LINK_LABEL_CHARS {
                    return false;
                }
            }
            continue;
        }
        if ch == '[' || ch == ']' {
            return false;
        }
    }
    normalize_link_label_into(raw, buf);
    !buf.is_empty() && link_defs.contains(buf.as_str())
}

/// Precomputes valid inline Markdown link tails `](...)` AND defined full reference link labels
/// `][ref]` outside backtick code spans and escapes, mapping the opening `(` or `[` byte index
/// to the byte index immediately after its closing `)` or `]` in strictly O(N) time.
fn precompute_protected_link_tails(
    line: &str,
    backtick_spans: &FxHashMap<usize, (usize, usize)>,
    link_defs: &FxHashSet<String>,
) -> FxHashMap<usize, usize> {
    let bytes = line.as_bytes();
    let mut tails = FxHashMap::default();
    let tail_index = InlineTailIndex::try_build(bytes);
    let need_refs = !link_defs.is_empty() && memchr::memchr(b']', bytes).is_some();
    if tail_index.is_none() && !need_refs {
        return tails;
    }
    let mut bracket_stack: Vec<BracketFrame> = Vec::new();
    let mut close_bracket: FxHashMap<usize, (usize, bool)> = FxHashMap::default();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() => {
                i += 2;
            }
            b'`' => {
                if let Some(&(_, after)) = backtick_spans.get(&i) {
                    i = after;
                } else {
                    while i < bytes.len() && bytes[i] == b'`' {
                        i += 1;
                    }
                }
            }
            b'[' => {
                if let Some(parent) = bracket_stack.last_mut() {
                    parent.has_inner_bracket = true;
                }
                bracket_stack.push(BracketFrame { open: i, has_inner_bracket: false });
                i += 1;
            }
            b']' => {
                if let Some(frame) = bracket_stack.pop() {
                    if need_refs {
                        close_bracket.insert(frame.open, (i, frame.has_inner_bracket));
                    }
                    if bytes.get(i + 1) == Some(&b'(') {
                        if let Some(ref idx) = tail_index {
                            if let Some(tail_end) = parse_inline_link_tail(bytes, i + 1, idx) {
                                tails.insert(i + 1, tail_end);
                                i = tail_end;
                                continue;
                            }
                        }
                    }
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    if need_refs {
        let mut label_buf = String::new();
        for &(close, _) in close_bracket.values() {
            let next = close + 1;
            if next < bytes.len() && bytes[next] == b'[' && !tails.contains_key(&next) {
                if let Some(&(ref_close, ref_has_inner)) = close_bracket.get(&next) {
                    if !ref_has_inner
                        && ref_close > next + 1
                        && matches_defined_ref_label_buf(
                            &line[next + 1..ref_close],
                            link_defs,
                            &mut label_buf,
                        )
                    {
                        tails.insert(next, ref_close + 1);
                    }
                }
            }
        }
    }
    tails
}

/// Structured result of filtering one Markdown line through [`MdHtmlFilter`], separating
/// visible prose from HTML `<pre>` / block `<code>` code text so HTML block content is never
/// reclassified as Markdown headings or fences.
#[derive(Default)]
struct MdHtmlOutput {
    prose: String,
    code: String,
}

/// Stateful linear-time filter for embedded HTML inside Markdown prose lines (outside fenced code
/// blocks and inline backtick code spans). Strips comments (`<!-- ... -->`), raw-text/RCDATA
/// blocks (`<script>`, `<style>`, `<title>`, `<textarea>`), multiline HTML opening tags (of any
/// size via streaming attribute classification), skipped/ignored subtrees (`<nav>`, `<footer>`,
/// `data-pagefind-ignore`, `data-talonsearch-ignore`, `hidden`), and HTML tags while routing
/// `<pre>` (preserving interior blank lines) and block `<code>` content to `code`, and protecting
/// backslash escapes (`\<`, `` \` ``, `\\`), inline backtick code spans, inline link tails
/// `](...)`, defined reference-link labels `][ref]`, and non-HTML angle brackets (`Vec<String>`,
/// `<site-dir>`, `<https://...>`).
#[derive(Default)]
struct MdHtmlFilter {
    in_comment: bool,
    raw_tag: Option<(TagName, bool)>,
    pending_tag: Option<PendingMdTag>,
    skip: SkipTag,
    pre_depth: usize,
    pre_code: String,
    code_depth: usize,
}

impl MdHtmlFilter {
    const fn is_skipping(&self) -> bool {
        self.in_comment
            || self.raw_tag.is_some()
            || self.pending_tag.is_some()
            || self.skip.is_active()
    }

    const fn is_active(&self) -> bool {
        self.is_skipping() || self.pre_depth > 0
    }

    const fn is_active_for(&self, block_html: bool) -> bool {
        self.is_active() || (block_html && self.code_depth > 0)
    }

    /// Takes any unfinished pending tag's bounded literal prefix when a block ends, respecting
    /// `self.skip` so an unclosed `<script` in one paragraph never leaks into the next block.
    fn take_aborted_pending_literal(&mut self) -> Option<String> {
        let pending = self.pending_tag.take()?;
        if pending.overflowed || pending.raw_prefix.is_empty() {
            return None;
        }
        if self.skip.skips_text(&pending.raw_prefix) {
            return None;
        }
        Some(pending.raw_prefix)
    }

    /// Aborts any unfinished multiline opening tag at a blank line, flushing its bounded literal
    /// prefix only when not inside a skipped subtree and not overflowed.
    fn abort_pending_tag(&mut self, blocks: &mut Vec<MdBlock<'_>>) {
        if let Some(raw) = self.take_aborted_pending_literal() {
            let mut out = MdHtmlOutput::default();
            self.push_visible(&raw, true, &mut out);
            emit_md_html_output(out, true, blocks);
        }
    }

    /// Flushes any unclosed pending tag or unclosed `<pre>` buffer at EOF.
    fn finish(&mut self, blocks: &mut Vec<MdBlock<'_>>) {
        self.abort_pending_tag(blocks);
        if !self.pre_code.is_empty() {
            blocks.push(MdBlock::Code(std::mem::take(&mut self.pre_code)));
        }
    }

    /// Applies a classified HTML tag (`PendingMdTag` metadata). Returns `true` if recognized as
    /// an HTML tag, or `false` if it should remain literal text.
    fn apply_tag_meta(
        &mut self,
        pending: &PendingMdTag,
        block_html: bool,
        out: &mut MdHtmlOutput,
    ) -> bool {
        let pname = pending.name.as_bytes();
        // When already skipping a custom element (e.g. `<widget-panel hidden>`), recognize nested
        // attribute-free opening tags of the same name (`<widget-panel>`) so nesting depth is
        // tracked accurately without turning `<site-dir>` into an HTML tag in ordinary Markdown.
        let matches_active_skip = self.skip.active_tag() == Some(pname);
        if !matches_active_skip && !is_md_html_tag_meta(pname, pending.is_end, pending.has_attrs) {
            return false;
        }
        let self_closing = !pending.is_end
            && (is_void_tag(pname)
                || (is_foreign_self_closing_tag(pname) && pending.trailing_slash));
        let tag = ParsedTag {
            name: pending.name.clone(),
            is_end: pending.is_end,
            self_closing,
            attrs: "",
        };
        let tname = tag.name.as_bytes();

        if !tag.is_end && !tag.self_closing && (is_raw_text_tag(tname) || is_rcdata_tag(tname)) {
            let emit_text = tname == b"textarea" && !self.skip.is_active() && !pending.has_ignore;
            self.raw_tag = Some((tag.name, emit_text));
            return true;
        }
        if self.skip.consume(&tag) {
            return true;
        }
        if !tag.is_end && (is_always_skipped_tag(tname) || tname == b"head" || pending.has_ignore) {
            if self.pre_depth == 0 && !is_inline_tag(tname) {
                push_word_sep(&mut out.prose);
            }
            self.skip.enter(&tag);
            return true;
        }
        if tname == b"pre" {
            if !tag.is_end && !tag.self_closing {
                if self.pre_depth == 0 {
                    push_word_sep(&mut out.prose);
                }
                self.pre_depth += 1;
            } else if tag.is_end && self.pre_depth > 0 {
                self.pre_depth -= 1;
                if self.pre_depth == 0 {
                    if !self.pre_code.is_empty() {
                        push_code_sep(&mut out.code);
                        out.code.push_str(&std::mem::take(&mut self.pre_code));
                    }
                    push_word_sep(&mut out.prose);
                }
            }
            return true;
        }
        if tname == b"code" {
            if !tag.is_end && !tag.self_closing {
                if self.pre_depth == 0 && block_html && self.code_depth == 0 {
                    push_word_sep(&mut out.prose);
                    push_code_sep(&mut out.code);
                }
                self.code_depth += 1;
            } else if tag.is_end && self.code_depth > 0 {
                self.code_depth -= 1;
                if self.pre_depth == 0 && self.code_depth == 0 {
                    push_word_sep(&mut out.prose);
                }
            }
            return true;
        }
        if self.pre_depth > 0 {
            if tname == b"br" {
                self.pre_code.push('\n');
            }
            return true;
        }
        if block_html && self.code_depth > 0 {
            if tname == b"br" {
                out.code.push('\n');
            }
            return true;
        }
        if !is_inline_tag(tname) {
            push_word_sep(&mut out.prose);
        }
        true
    }

    fn push_visible(&mut self, chunk: &str, block_html: bool, out: &mut MdHtmlOutput) {
        if self.skip.skips_text(chunk) {
            return;
        }
        if self.pre_depth > 0 {
            self.pre_code.push_str(&decode_html_entities(chunk));
        } else if block_html && self.code_depth > 0 {
            out.code.push_str(&decode_html_entities(chunk));
        } else if block_html {
            out.prose.push_str(&decode_html_entities(chunk));
        } else {
            out.prose.push_str(chunk);
        }
    }

    fn process_line_parts(
        &mut self,
        line: &str,
        block_html: bool,
        link_defs: &FxHashSet<String>,
    ) -> MdHtmlOutput {
        let bytes = line.as_bytes();
        if !self.is_active_for(block_html) && memchr::memchr(b'<', bytes).is_none() {
            let prose =
                if block_html { decode_html_entities(line).into_owned() } else { line.to_owned() };
            return MdHtmlOutput { prose, code: String::new() };
        }
        // Inside CommonMark HTML blocks (`block_html == true`) or `<pre>`, content is raw HTML,
        // never Markdown inline syntax (backtick code spans, backslash escapes, or link tails).
        let spans = if !block_html && self.pre_depth == 0 && memchr::memchr(b'`', bytes).is_some() {
            precompute_backtick_spans_bytes(bytes)
        } else {
            FxHashMap::default()
        };
        let link_tails = if !block_html && self.pre_depth == 0 {
            precompute_protected_link_tails(line, &spans, link_defs)
        } else {
            FxHashMap::default()
        };
        let mut trust_quotes = true;
        let mut no_inline_comment_close = false;
        let mut no_cdata_close = false;
        let mut no_pi_close = false;
        let mut no_decl_close = false;
        let mut out = MdHtmlOutput::default();
        let mut i = 0usize;

        // Continue an unfinished multiline HTML tag carried from an earlier line.
        if let Some(mut pending) = self.pending_tag.take() {
            if line.trim().is_empty() {
                if !pending.overflowed && !pending.raw_prefix.is_empty() {
                    self.push_visible(&pending.raw_prefix, block_html, &mut out);
                }
            } else {
                match pending.feed(bytes, &mut true) {
                    PendingStep::Closed(close_idx) => {
                        pending.push_raw_prefix(&line[..=close_idx], true);
                        if !self.apply_tag_meta(&pending, block_html, &mut out)
                            && !pending.overflowed
                        {
                            self.push_visible(&pending.raw_prefix, block_html, &mut out);
                        }
                        i = close_idx + 1;
                    }
                    PendingStep::Incomplete => {
                        pending.push_raw_prefix(line, true);
                        pending.feed_newline();
                        self.pending_tag = Some(pending);
                        return out;
                    }
                    PendingStep::Invalid => {
                        if !pending.overflowed && !pending.raw_prefix.is_empty() {
                            self.push_visible(&pending.raw_prefix, block_html, &mut out);
                            if self.pre_depth == 0 {
                                push_word_sep(&mut out.prose);
                            }
                        }
                    }
                }
            }
        }

        while i < bytes.len() {
            if self.in_comment {
                if let Some(end) = find_bytes(&bytes[i..], b"-->") {
                    i += end + 3;
                    self.in_comment = false;
                } else {
                    break;
                }
                continue;
            }
            if let Some((raw_name, emit_text)) = self.raw_tag.as_ref() {
                if let Some((tag_start, after_tag)) =
                    find_close_tag_in(bytes, i, raw_name.as_bytes(), &mut trust_quotes)
                {
                    if *emit_text && !self.skip.is_active() {
                        if self.pre_depth > 0 {
                            self.pre_code.push_str(&decode_html_entities(&line[i..tag_start]));
                        } else if block_html {
                            push_word_sep(&mut out.prose);
                            out.prose.push_str(&decode_html_entities(&line[i..tag_start]));
                            push_word_sep(&mut out.prose);
                        } else {
                            push_word_sep(&mut out.prose);
                            out.prose.push_str(&line[i..tag_start]);
                            push_word_sep(&mut out.prose);
                        }
                    }
                    self.raw_tag = None;
                    i = after_tag;
                } else {
                    if *emit_text && !self.skip.is_active() {
                        if self.pre_depth > 0 {
                            self.pre_code.push_str(&decode_html_entities(&line[i..]));
                        } else if block_html {
                            push_word_sep(&mut out.prose);
                            out.prose.push_str(&decode_html_entities(&line[i..]));
                        } else {
                            push_word_sep(&mut out.prose);
                            out.prose.push_str(&line[i..]);
                        }
                    }
                    break;
                }
                continue;
            }
            let in_code = self.pre_depth > 0 || (block_html && self.code_depth > 0);
            let md_inline = !block_html && !in_code;
            // Markdown backslash escapes (`\<`, `` \` ``, `\\`, etc.), inline backtick spans, and
            // link tails apply throughout Markdown inline prose (`md_inline`) — including while
            // `self.skip` is active so `` `</span>` ``, `\</span>`, or `[x](/u "</span>")` inside
            // an ignored inline span cannot close it prematurely — while HTML blocks (`block_html`)
            // and `<pre>`/`<code>` never interpret Markdown inline syntax.
            if md_inline && bytes[i] == b'\\' {
                if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
                    if !self.skip.skips_text(&line[i..i + 2]) {
                        out.prose.push_str(&line[i..i + 2]);
                    }
                    i += 2;
                } else {
                    if !self.skip.skips_text("\\") {
                        out.prose.push('\\');
                    }
                    i += 1;
                }
                continue;
            }
            if md_inline && bytes[i] == b'`' {
                let start = i;
                let end = if let Some(&(_, after)) = spans.get(&start) {
                    after
                } else {
                    while i < bytes.len() && bytes[i] == b'`' {
                        i += 1;
                    }
                    i
                };
                if !self.skip.skips_text(&line[start..end]) {
                    out.prose.push_str(&line[start..end]);
                }
                i = end;
                continue;
            }
            if md_inline && matches!(bytes[i], b'(' | b'[') {
                if let Some(&tail_end) = link_tails.get(&i) {
                    if !self.skip.skips_text(&line[i..tail_end]) {
                        out.prose.push_str(&line[i..tail_end]);
                    }
                    i = tail_end;
                    continue;
                }
                if !self.skip.skips_text(&line[i..=i]) {
                    out.prose.push(bytes[i] as char);
                }
                i += 1;
                continue;
            }
            if bytes[i] != b'<' {
                let start = i;
                let next = if !md_inline {
                    memchr::memchr(b'<', &bytes[start..])
                } else if link_tails.is_empty() {
                    memchr::memchr3(b'<', b'`', b'\\', &bytes[start..])
                } else {
                    bytes[start..].iter().position(|&b| {
                        b == b'<' || b == b'`' || b == b'\\' || b == b'(' || b == b'['
                    })
                };
                i = next.map_or(bytes.len(), |off| start + off);
                self.push_visible(&line[start..i], block_html, &mut out);
                continue;
            }

            let rest = &bytes[i..];
            if rest.starts_with(b"<!--") {
                let inside = i + 4;
                if bytes[inside..].starts_with(b">") {
                    i = inside + 1;
                } else if bytes[inside..].starts_with(b"->") {
                    i = inside + 2;
                } else if block_html {
                    self.in_comment = true;
                    i = inside;
                } else if !no_inline_comment_close {
                    // CommonMark § 6.6: an inline HTML comment inside a paragraph or heading must
                    // close with `-->` in the same inline block; an unclosed `<!--` stays literal
                    // text instead of swallowing the rest of the page.
                    if let Some(end) = find_bytes(&bytes[inside..], b"-->") {
                        i = inside + end + 3;
                    } else {
                        no_inline_comment_close = true;
                        self.push_visible("<!--", block_html, &mut out);
                        i = inside;
                    }
                } else {
                    self.push_visible("<!--", block_html, &mut out);
                    i = inside;
                }
                continue;
            }
            if rest.starts_with(b"<![CDATA[") {
                let inside = i + 9;
                if !no_cdata_close {
                    if let Some(end) = find_bytes(&bytes[inside..], b"]]>") {
                        self.push_visible(&line[inside..inside + end], block_html, &mut out);
                        i = inside + end + 3;
                        continue;
                    }
                    no_cdata_close = true;
                }
            }
            if rest.starts_with(b"<?") && !no_pi_close {
                if let Some(end) = find_bytes(&bytes[i + 1..], b"?>") {
                    i = i + 1 + end + 2;
                    continue;
                }
                no_pi_close = true;
            }
            if rest.get(1) == Some(&b'!')
                && rest.get(2).is_some_and(u8::is_ascii_alphabetic)
                && !no_decl_close
            {
                if let Some(end) = memchr::memchr(b'>', &bytes[i + 3..]) {
                    i = i + 3 + end + 1;
                    continue;
                }
                no_decl_close = true;
            }

            let is_end = rest.get(1) == Some(&b'/');
            let name_start = i + 1 + usize::from(is_end);
            if bytes.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
                let mut name_end = name_start + 1;
                while name_end < bytes.len()
                    && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'-')
                {
                    name_end += 1;
                }
                let sep_ok = name_end == bytes.len() || b" \t\n\r\x0c/>".contains(&bytes[name_end]);
                if sep_ok && is_valid_md_tag_name_raw(&bytes[name_start..name_end]) {
                    let name = TagName::from_raw(&line[name_start..name_end]);
                    let mut pending = PendingMdTag::new(name, is_end);
                    match pending.feed(&bytes[name_end..], &mut trust_quotes) {
                        PendingStep::Closed(off) => {
                            let tag_end = name_end + off + 1;
                            if self.apply_tag_meta(&pending, block_html, &mut out) {
                                i = tag_end;
                                continue;
                            }
                        }
                        PendingStep::Incomplete => {
                            pending.push_raw_prefix(&line[i..], false);
                            pending.feed_newline();
                            self.pending_tag = Some(pending);
                            break;
                        }
                        PendingStep::Invalid => {}
                    }
                }
            }

            self.push_visible("<", block_html, &mut out);
            i += 1;
        }

        // Preserve line breaks (including interior blank lines) inside open `<pre>` blocks so
        // Markdown `<pre>` exports byte-for-byte identical code to HTML `<pre>`.
        if self.pre_depth > 0 && !self.skip.is_active() {
            self.pre_code.push('\n');
        }
        out
    }

    #[cfg(test)]
    fn process_line<'a>(&mut self, line: &'a str) -> Cow<'a, str> {
        Cow::Owned(self.process_line_parts(line, false, &FxHashSet::default()).prose)
    }
}

/// Maximum nested Markdown container depth (blockquotes + list items) tracked per line so
/// pathological nesting stays strictly O(N).
const MAX_MD_CONTAINER_DEPTH: usize = 64;
/// Maximum character length of a CommonMark § 4.7 link reference label.
const MAX_LINK_LABEL_CHARS: usize = 999;
/// Maximum lines/bytes scanned for a multiline CommonMark link reference title.
const MAX_LINK_TITLE_LINES: usize = 64;
const MAX_LINK_TITLE_BYTES: usize = 16 * 1024;

/// Zero-copy line cursor tracking byte position, visual column, and virtual spaces left over
/// from partially consumed tabs (4-column CommonMark tab stops).
#[derive(Clone, Copy)]
struct LineCursor<'a> {
    line: &'a str,
    byte_idx: usize,
    col: usize,
    pending_spaces: usize,
}

impl<'a> LineCursor<'a> {
    const fn new(line: &'a str) -> Self {
        Self { line, byte_idx: 0, col: 0, pending_spaces: 0 }
    }

    fn is_blank(&self) -> bool {
        // ASCII fast path (first byte decides most lines); a non-ASCII byte falls back to the
        // Unicode `trim` semantics for tails that start with ASCII whitespace.
        let bytes = self.line.as_bytes();
        let mut i = self.byte_idx;
        while i < bytes.len() {
            let b = bytes[i];
            if b >= 0x80 {
                return self.line[self.byte_idx..].trim().is_empty();
            }
            if !ASCII_WS_TABLE[usize::from(b)] {
                return false;
            }
            i += 1;
        }
        true
    }

    fn leading_cols(&self) -> usize {
        let mut cols = self.pending_spaces;
        let mut col = self.col;
        for &b in &self.line.as_bytes()[self.byte_idx..] {
            match b {
                b' ' => {
                    cols += 1;
                    col += 1;
                }
                b'\t' => {
                    let advance = 4 - (col % 4);
                    cols += advance;
                    col += advance;
                }
                _ => break,
            }
        }
        cols
    }

    /// Consumes exactly `needed` visual columns of leading whitespace (splitting a tab into
    /// virtual spaces when necessary), returning `false` without mutating if fewer columns exist.
    fn consume_cols(&mut self, needed: usize) -> bool {
        if needed == 0 {
            return true;
        }
        if self.leading_cols() < needed {
            return false;
        }
        let mut rem = needed;
        if self.pending_spaces > 0 {
            let take = self.pending_spaces.min(rem);
            self.pending_spaces -= take;
            rem -= take;
        }
        let bytes = self.line.as_bytes();
        while rem > 0 && self.byte_idx < bytes.len() {
            match bytes[self.byte_idx] {
                b' ' => {
                    self.byte_idx += 1;
                    self.col += 1;
                    rem -= 1;
                }
                b'\t' => {
                    let advance = 4 - (self.col % 4);
                    self.byte_idx += 1;
                    self.col += advance;
                    if advance <= rem {
                        rem -= advance;
                    } else {
                        self.pending_spaces = advance - rem;
                        rem = 0;
                    }
                }
                _ => break,
            }
        }
        true
    }

    /// Consumes a CommonMark blockquote marker (`>` preceded by at most 3 spaces, followed by an
    /// optional single space column), returning `false` without mutating on mismatch.
    fn consume_blockquote(&mut self) -> bool {
        // Fast reject: with no pending tab spaces, the marker must be the first byte after at
        // most three spaces; a tab there falls through to the general path below.
        if self.pending_spaces == 0 {
            let bytes = self.line.as_bytes();
            let mut j = self.byte_idx;
            let mut spaces = 0usize;
            while spaces < 3 && bytes.get(j) == Some(&b' ') {
                j += 1;
                spaces += 1;
            }
            match bytes.get(j) {
                Some(&b'>' | &b'\t') => {}
                _ => return false,
            }
        }
        let lead = self.leading_cols();
        if lead > 3 {
            return false;
        }
        let mut probe = *self;
        let _ = probe.consume_cols(lead);
        if probe.pending_spaces > 0 {
            return false;
        }
        if probe.line.as_bytes().get(probe.byte_idx) != Some(&b'>') {
            return false;
        }
        probe.byte_idx += 1;
        probe.col += 1;
        let _ = probe.consume_cols(1);
        *self = probe;
        true
    }

    /// Consumes a CommonMark list-item marker (`-`, `*`, `+`, or `1.` / `1)`) preceded by at most
    /// 3 spaces, returning `(content_indent, marker_byte)`. Per CommonMark § 5.2, an ordered list
    /// item interrupting an outside paragraph requires start number 1 and non-empty content,
    /// whereas a sibling item continuing a list of the same marker (`sibling_marker`) does not.
    fn consume_list_item(
        &mut self,
        interrupting_paragraph: bool,
        sibling_marker: Option<u8>,
    ) -> Option<(usize, u8)> {
        // Fast reject like `consume_blockquote`: the marker must be the first byte after at
        // most three spaces (a tab falls through to the general path).
        if self.pending_spaces == 0 {
            let bytes = self.line.as_bytes();
            let mut j = self.byte_idx;
            let mut spaces = 0usize;
            while spaces < 3 && bytes.get(j) == Some(&b' ') {
                j += 1;
                spaces += 1;
            }
            match bytes.get(j).copied() {
                Some(b'-' | b'*' | b'+' | b'0'..=b'9' | b'\t') => {}
                _ => return None,
            }
        }
        let lead = self.leading_cols();
        if lead > 3 {
            return None;
        }
        let mut probe = *self;
        let _ = probe.consume_cols(lead);
        if probe.pending_spaces > 0 {
            return None;
        }
        let rest = &probe.line[probe.byte_idx..];
        let rbytes = rest.as_bytes();
        if rbytes.is_empty() {
            return None;
        }

        let (marker_len, marker) = if matches!(rbytes[0], b'-' | b'*' | b'+') {
            (1, rbytes[0])
        } else {
            let digits = rbytes.iter().take_while(|b| b.is_ascii_digit()).count();
            if digits > 0
                && digits <= 9
                && rbytes.get(digits).is_some_and(|&b| b == b'.' || b == b')')
            {
                let delim = rbytes[digits];
                let is_sibling = sibling_marker == Some(delim);
                if interrupting_paragraph
                    && !is_sibling
                    && rest[..digits].parse::<u32>().ok() != Some(1)
                {
                    return None;
                }
                (digits + 1, delim)
            } else {
                return None;
            }
        };

        probe.byte_idx += marker_len;
        probe.col += marker_len;

        let is_sibling = sibling_marker == Some(marker);
        let after_blank = probe.is_blank();
        if after_blank {
            if interrupting_paragraph && !is_sibling {
                return None;
            }
            *self = probe;
            return Some((lead + marker_len + 1, marker));
        }

        let ws_cols = probe.leading_cols();
        if ws_cols == 0 {
            return None;
        }
        // CommonMark § 5.2: >=5 spaces after marker starts indented code; marker consumes 1 space.
        let space_cols = if ws_cols >= 5 { 1 } else { ws_cols };
        let _ = probe.consume_cols(space_cols);
        *self = probe;
        Some((lead + marker_len + space_cols, marker))
    }

    fn materialize_rest(&self) -> Cow<'a, str> {
        let tail = &self.line[self.byte_idx..];
        if self.pending_spaces == 0 {
            Cow::Borrowed(tail)
        } else {
            let mut s = String::with_capacity(self.pending_spaces + tail.len());
            for _ in 0..self.pending_spaces {
                s.push(' ');
            }
            s.push_str(tail);
            Cow::Owned(s)
        }
    }
}

/// Active CommonMark container block on the Phase 1 stack.
#[derive(Clone, Copy)]
enum MdContainer {
    BlockQuote,
    ListItem { content_indent: usize, marker: u8 },
}

/// CommonMark § 4.6 HTML block kinds with their exact start and termination rules.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HtmlBlockKind {
    /// Type 1: `<pre>`, `<script>`, `<style>`, `<textarea>`; continues across blank lines until
    /// a line containing the matching closing tag.
    Type1(&'static [u8]),
    /// Type 2: `<!--`; continues across blank lines until `-->`.
    Type2,
    /// Type 3: `<?`; continues across blank lines until `?>`.
    Type3,
    /// Type 4: `<!` + ASCII letter; continues across blank lines until `>`.
    Type4,
    /// Type 5: `<![CDATA[`; continues across blank lines until `]]>`.
    Type5,
    /// Type 6: standard block HTML tag; interrupts paragraphs and terminates on a blank line.
    Type6,
    /// Type 7: single complete open/close tag alone on a line; cannot interrupt a paragraph and
    /// terminates on a blank line.
    Type7,
}

impl HtmlBlockKind {
    const fn ends_on_blank_line(self) -> bool {
        matches!(self, Self::Type6 | Self::Type7)
    }
}

/// Active CommonMark leaf block inside Phase 1.
enum MdLeaf<'a> {
    Fence { ch: u8, len: usize, indent: usize, container_depth: usize, code: String },
    IndentedCode { container_depth: usize, code: String, pending_blanks: usize },
    HtmlBlock { kind: HtmlBlockKind, container_depth: usize, lines: Vec<Cow<'a, str>> },
    Paragraph { container_depth: usize, lines: Cow<'a, str> },
}

/// Raw Phase 1 block emitted before Phase 2 HTML filtering (so all `link_defs` across the entire
/// document are collected before inline HTML filtering protects defined `[text][ref]` labels).
enum RawMdBlock<'a> {
    Heading { level: u8, text: Cow<'a, str> },
    Code(String),
    HtmlBlock { kind: HtmlBlockKind, lines: Vec<Cow<'a, str>> },
    Paragraph(Cow<'a, str>),
}

/// Final Phase 2 block emitted after HTML filtering and ready for title discovery & streaming.
enum MdBlock<'a> {
    Heading {
        level: u8,
        text: Cow<'a, str>,
    },
    Code(String),
    /// Already-decoded visible text emitted from a CommonMark HTML block (must not be re-fed
    /// through Markdown inline stripping).
    HtmlText(Cow<'a, str>),
    Paragraph(Cow<'a, str>),
}

struct ParsedMarkdown<'a> {
    link_defs: FxHashSet<String>,
    blocks: Vec<MdBlock<'a>>,
}

/// Matches `containers` from outermost inward against `cur`, returning the number of containers
/// matched. Blank lines keep `ListItem` containers open while closing unquoted `BlockQuote`s.
fn match_containers(cur: &mut LineCursor<'_>, containers: &[MdContainer]) -> usize {
    let mut matched = 0usize;
    for &container in containers {
        match container {
            MdContainer::BlockQuote => {
                if cur.consume_blockquote() {
                    matched += 1;
                } else {
                    break;
                }
            }
            MdContainer::ListItem { content_indent, .. } => {
                if cur.is_blank() || cur.consume_cols(content_indent) {
                    matched += 1;
                } else {
                    break;
                }
            }
        }
    }
    matched
}

/// Parses a Setext heading underline (`===` -> H1, `---` -> H2) preceded by at most 3 spaces.
fn parse_setext_underline(line: &str) -> Option<u8> {
    let trimmed = strip_up_to_3_spaces(line).trim_end_matches([' ', '\t']);
    let &first = trimmed.as_bytes().first()?;
    if first != b'=' && first != b'-' {
        return None;
    }
    trimmed.bytes().all(|b| b == first).then_some(if first == b'=' { 1 } else { 2 })
}

/// Parses a CommonMark link destination at the start of `s`, returning the remaining slice after
/// the destination on success.
fn parse_link_dest_slice(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    if bytes[0] == b'<' {
        let mut i = 1usize;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if i + 1 < bytes.len() => i += 2,
                b'<' | 0..=0x1f | 0x7f => return None,
                b'>' => return Some(&s[i + 1..]),
                _ => i += 1,
            }
        }
        None
    } else {
        let mut i = 0usize;
        let mut parens = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b' ' | b'\t' => break,
                0..=0x1f | 0x7f => return None,
                b'\\' if i + 1 < bytes.len() => i += 2,
                b'(' => {
                    parens += 1;
                    if parens > 32 {
                        return None;
                    }
                    i += 1;
                }
                b')' => {
                    if parens == 0 {
                        return None;
                    }
                    parens -= 1;
                    i += 1;
                }
                _ => i += 1,
            }
        }
        (i > 0 && parens == 0).then(|| &s[i..])
    }
}

/// Scans a CommonMark link reference title (`"..."`, `'...'`, or `(...)`) starting at `title_raw`
/// on `lines[start_line]`, continuing across lines within `containers` up to
/// `MAX_LINK_TITLE_LINES` / `MAX_LINK_TITLE_BYTES`. Returns `Some(total_lines_consumed)` if the
/// title closes with only trailing whitespace on its closing line.
fn scan_link_ref_title(
    lines: &[&str],
    containers: &[MdContainer],
    start_line: usize,
    title_raw: &str,
) -> Option<usize> {
    let &open = title_raw.as_bytes().first()?;
    let close_ch = match open {
        b'"' => b'"',
        b'\'' => b'\'',
        b'(' => b')',
        _ => return None,
    };

    let mut total_bytes = 0usize;
    let max_end = lines.len().min(start_line + MAX_LINK_TITLE_LINES);
    for (offset, &raw_tline) in lines[start_line..max_end].iter().enumerate() {
        let slice_cow: Cow<'_, str> = if offset == 0 {
            Cow::Borrowed(&title_raw[1..])
        } else {
            let mut cur_k = LineCursor::new(raw_tline);
            if match_containers(&mut cur_k, containers) < containers.len() || cur_k.is_blank() {
                return None;
            }
            cur_k.materialize_rest()
        };
        let s = slice_cow.as_ref();
        total_bytes = total_bytes.saturating_add(s.len() + 1);
        if total_bytes > MAX_LINK_TITLE_BYTES {
            return None;
        }
        let bytes = s.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if open == b'(' && b == b'(' {
                return None;
            }
            if b == close_ch {
                return s[i + 1..].trim().is_empty().then_some(start_line + offset + 1);
            }
            i += 1;
        }
    }
    None
}

/// Scans a bounded CommonMark § 4.7 link reference label `[label]:` starting at `first_rest`
/// on `lines[0]`, continuing across lines within `containers` up to `MAX_LINK_LABEL_CHARS`
/// characters and `MAX_LINK_TITLE_LINES` lines. Respects backslash escapes, rejects GFM footnotes
/// (`[^...]:`) and unescaped inner `[`/`]`, and returns `(normalized_label, end_line_idx,
/// remaining_after_colon_on_end_line)`.
fn scan_link_ref_label(
    lines: &[&str],
    containers: &[MdContainer],
    first_rest: &str,
) -> Option<(String, usize, String)> {
    let rest0 = strip_up_to_3_spaces(first_rest);
    if !rest0.starts_with('[') || rest0.starts_with("[^") {
        return None;
    }
    let mut raw_label = String::new();
    let mut label_chars = 0usize;
    let max_end = lines.len().min(MAX_LINK_TITLE_LINES);

    for (line_idx, &raw_line) in lines[..max_end].iter().enumerate() {
        let slice_cow: Cow<'_, str> = if line_idx == 0 {
            Cow::Borrowed(&rest0[1..])
        } else {
            let mut cur_k = LineCursor::new(raw_line);
            if match_containers(&mut cur_k, containers) < containers.len() || cur_k.is_blank() {
                return None;
            }
            if !raw_label.is_empty() {
                raw_label.push(' ');
                label_chars += 1;
                if label_chars > MAX_LINK_LABEL_CHARS {
                    return None;
                }
            }
            cur_k.materialize_rest()
        };
        let s = slice_cow.as_ref();
        let mut chars = s.char_indices().peekable();
        while let Some((byte_idx, ch)) = chars.next() {
            if ch == '\\' {
                raw_label.push('\\');
                label_chars += 1;
                if let Some((_, escaped)) = chars.next() {
                    raw_label.push(escaped);
                    label_chars += 1;
                }
                if label_chars > MAX_LINK_LABEL_CHARS {
                    return None;
                }
                continue;
            }
            if ch == '[' {
                return None;
            }
            if ch == ']' {
                let after = &s[byte_idx + 1..];
                let after_colon = after.strip_prefix(':')?;
                let label = normalize_link_label(&raw_label);
                if label.is_empty() {
                    return None;
                }
                return Some((label, line_idx, after_colon.trim_start().to_owned()));
            }
            raw_label.push(ch);
            label_chars += 1;
            if label_chars > MAX_LINK_LABEL_CHARS {
                return None;
            }
        }
    }
    None
}

/// Attempts to consume a single-line or multiline CommonMark § 4.7 link reference definition
/// (including multiline labels, destinations, and titles) starting at `lines[0]` (whose
/// container-stripped content is `first_rest`), returning `(normalized_label, lines_consumed)`.
/// Rejects GFM footnotes (`[^...]:`) and prose notices (`[Warning]: Never ...`), and falls back
/// to a valid destination-only definition when a subsequent line does not form a valid standalone
/// title.
fn try_consume_link_ref_def(
    lines: &[&str],
    containers: &[MdContainer],
    first_rest: &str,
) -> Option<(String, usize)> {
    let (label, label_end_line, after_colon) = scan_link_ref_label(lines, containers, first_rest)?;

    let best_lines = if after_colon.is_empty() {
        // Destination on the line after `]:` (cannot be blank or dedent out of active containers).
        let dest_line = label_end_line + 1;
        let line_d = *lines.get(dest_line)?;
        let mut cur_d = LineCursor::new(line_d);
        if match_containers(&mut cur_d, containers) < containers.len() || cur_d.is_blank() {
            return None;
        }
        let rest_d = cur_d.materialize_rest();
        let after_dest = parse_link_dest_slice(rest_d.trim_start())?;
        if after_dest.trim().is_empty() {
            dest_line + 1
        } else if after_dest.starts_with([' ', '\t']) {
            let consumed =
                scan_link_ref_title(lines, containers, dest_line, after_dest.trim_start())?;
            return Some((label, consumed));
        } else {
            return None;
        }
    } else {
        let after_dest = parse_link_dest_slice(&after_colon)?;
        if after_dest.trim().is_empty() {
            label_end_line + 1
        } else if after_dest.starts_with([' ', '\t']) {
            let consumed =
                scan_link_ref_title(lines, containers, label_end_line, after_dest.trim_start())?;
            return Some((label, consumed));
        } else {
            return None;
        }
    };

    // Check for an optional standalone title starting on `lines[best_lines]`.
    let Some(&title_line0) = lines.get(best_lines) else {
        return Some((label, best_lines));
    };
    let mut tcur0 = LineCursor::new(title_line0);
    if match_containers(&mut tcur0, containers) < containers.len() || tcur0.is_blank() {
        return Some((label, best_lines));
    }
    let t_rest0 = tcur0.materialize_rest();
    let consumed = scan_link_ref_title(lines, containers, best_lines, t_rest0.trim_start())
        .unwrap_or(best_lines);
    Some((label, consumed))
}

/// CommonMark 0.31.2 § 4.6 Type 6 block HTML tag names.
const fn is_commonmark_type6_tag(name: &str) -> bool {
    matches!(
        name.as_bytes(),
        b"address"
            | b"article"
            | b"aside"
            | b"base"
            | b"basefont"
            | b"blockquote"
            | b"body"
            | b"caption"
            | b"center"
            | b"col"
            | b"colgroup"
            | b"dd"
            | b"details"
            | b"dialog"
            | b"dir"
            | b"div"
            | b"dl"
            | b"dt"
            | b"fieldset"
            | b"figcaption"
            | b"figure"
            | b"footer"
            | b"form"
            | b"frame"
            | b"frameset"
            | b"h1"
            | b"h2"
            | b"h3"
            | b"h4"
            | b"h5"
            | b"h6"
            | b"head"
            | b"header"
            | b"hr"
            | b"html"
            | b"iframe"
            | b"legend"
            | b"li"
            | b"link"
            | b"main"
            | b"menu"
            | b"menuitem"
            | b"nav"
            | b"noframes"
            | b"ol"
            | b"optgroup"
            | b"option"
            | b"p"
            | b"param"
            | b"search"
            | b"section"
            | b"summary"
            | b"table"
            | b"tbody"
            | b"td"
            | b"tfoot"
            | b"th"
            | b"thead"
            | b"title"
            | b"tr"
            | b"track"
            | b"ul"
    )
}

fn contains_close_tag(bytes: &[u8], name: &[u8]) -> bool {
    let mut at = 0usize;
    while let Some(off) = memchr::memchr(b'<', &bytes[at..]) {
        let pos = at + off + 1;
        at = pos;
        let Some(after_slash) = bytes[pos..].strip_prefix(b"/") else {
            continue;
        };
        let Some((found, rest)) = after_slash.split_at_checked(name.len()) else {
            break;
        };
        if found.eq_ignore_ascii_case(name) {
            let mut j = 0usize;
            while j < rest.len() && b" \t\n\r\x0c".contains(&rest[j]) {
                j += 1;
            }
            if rest.get(j) == Some(&b'>') {
                return true;
            }
        }
    }
    false
}

/// Classifies whether `rest` (after container prefixes and up to 3 leading spaces) begins a
/// CommonMark § 4.6 HTML block (Types 1–7). Type 7 only matches when `allow_type7` is `true`
/// (i.e. not interrupting an active paragraph).
fn parse_html_block_start(rest: &str, allow_type7: bool) -> Option<HtmlBlockKind> {
    let trimmed = strip_up_to_3_spaces(rest);
    let bytes = trimmed.as_bytes();
    if !bytes.starts_with(b"<") {
        return None;
    }
    if bytes.starts_with(b"<!--") {
        return Some(HtmlBlockKind::Type2);
    }
    if bytes.starts_with(b"<?") {
        return Some(HtmlBlockKind::Type3);
    }
    if bytes.starts_with(b"<![CDATA[") {
        return Some(HtmlBlockKind::Type5);
    }
    if bytes.get(1) == Some(&b'!') && bytes.get(2).is_some_and(u8::is_ascii_alphabetic) {
        return Some(HtmlBlockKind::Type4);
    }

    let is_end = bytes.get(1) == Some(&b'/');
    let name_start = 1 + usize::from(is_end);
    if !bytes.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    let mut name_end = name_start + 1;
    while name_end < bytes.len()
        && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'-')
    {
        name_end += 1;
    }
    let after = &bytes[name_end..];
    if !after.is_empty() && !b" \t\n\r\x0c/>".contains(&after[0]) {
        return None;
    }
    let raw_name = &bytes[name_start..name_end];
    if raw_name.len() <= 16 && !raw_name.contains(&b'-') {
        let mut lower = [0u8; 16];
        for (dst, &src) in lower.iter_mut().zip(raw_name) {
            *dst = src.to_ascii_lowercase();
        }
        let name = std::str::from_utf8(&lower[..raw_name.len()]).ok()?;

        // Type 1: `<pre>`, `<script>`, `<style>`, `<textarea>` opening tags followed by ws, `>`, or EOL.
        if !is_end && (after.is_empty() || matches!(after[0], b' ' | b'\t' | b'>')) {
            match name {
                "pre" => return Some(HtmlBlockKind::Type1(b"pre")),
                "script" => return Some(HtmlBlockKind::Type1(b"script")),
                "style" => return Some(HtmlBlockKind::Type1(b"style")),
                "textarea" => return Some(HtmlBlockKind::Type1(b"textarea")),
                _ => {}
            }
        }

        // Type 6: standard block HTML tag followed by ws, EOL, `>`, or `/>` (open tag only).
        let type6_sep = after.is_empty()
            || matches!(after[0], b' ' | b'\t' | b'>')
            || (!is_end && after.starts_with(b"/>"));
        if type6_sep && is_commonmark_type6_tag(name) {
            return Some(HtmlBlockKind::Type6);
        }
    }

    // Type 7: single complete open/close HTML tag alone on the line (cannot interrupt paragraph).
    if allow_type7 && is_valid_md_tag_name_raw(raw_name) {
        let name = TagName::from_raw(&trimmed[name_start..name_end]);
        let mut probe = PendingMdTag::new(name, is_end);
        if let PendingStep::Closed(off) = probe.feed(after, &mut true) {
            if is_md_html_tag_meta(probe.name.as_bytes(), probe.is_end, probe.has_attrs)
                && trimmed[name_end + off + 1..].trim().is_empty()
            {
                return Some(HtmlBlockKind::Type7);
            }
        }
    }
    None
}

fn html_block_ends_on_line(kind: HtmlBlockKind, line: &str) -> bool {
    let bytes = line.as_bytes();
    match kind {
        HtmlBlockKind::Type1(tag_name) => contains_close_tag(bytes, tag_name),
        HtmlBlockKind::Type2 => find_bytes(bytes, b"-->").is_some(),
        HtmlBlockKind::Type3 => find_bytes(bytes, b"?>").is_some(),
        HtmlBlockKind::Type4 => memchr::memchr(b'>', bytes).is_some(),
        HtmlBlockKind::Type5 => find_bytes(bytes, b"]]>").is_some(),
        HtmlBlockKind::Type6 | HtmlBlockKind::Type7 => false,
    }
}

fn emit_md_html_output(out: MdHtmlOutput, html_plain: bool, blocks: &mut Vec<MdBlock<'_>>) {
    let trimmed = out.prose.trim();
    if !trimmed.is_empty() {
        let s = if trimmed.len() == out.prose.len() { out.prose } else { trimmed.to_owned() };
        if html_plain {
            blocks.push(MdBlock::HtmlText(Cow::Owned(s)));
        } else {
            blocks.push(MdBlock::Paragraph(Cow::Owned(s)));
        }
    }
    if !out.code.is_empty() {
        blocks.push(MdBlock::Code(out.code));
    }
}

fn flush_raw_leaf<'a>(
    leaf: &mut Option<MdLeaf<'a>>,
    raw_blocks: &mut Vec<RawMdBlock<'a>>,
    _blank: bool,
) {
    let Some(active) = leaf.take() else {
        return;
    };
    match active {
        MdLeaf::Fence { code, .. } | MdLeaf::IndentedCode { code, .. } => {
            if !code.is_empty() {
                raw_blocks.push(RawMdBlock::Code(code));
            }
        }
        MdLeaf::HtmlBlock { kind, lines, .. } => {
            if !lines.is_empty() {
                raw_blocks.push(RawMdBlock::HtmlBlock { kind, lines });
            }
        }
        MdLeaf::Paragraph { lines, .. } => {
            if !lines.is_empty() {
                raw_blocks.push(RawMdBlock::Paragraph(lines));
            }
        }
    }
}

/// Phase 1 + Phase 2a: single-pass CommonMark container-stack block scanner (`pulldown-cmark`-
/// inspired) followed by stateful HTML filtering with the complete page-level `link_defs`.
/// Maintains an explicit `Vec<MdContainer>` stack (`BlockQuote`, `ListItem { content_indent, marker }`),
/// tracks CommonMark § 4.6 HTML blocks Types 1–7, resolves single- and multiline link reference
/// definitions across the whole document before inline HTML filtering, and emits a flat
/// `Vec<MdBlock>` used for both title discovery and streaming section emission.
fn parse_markdown_blocks(body_md: &str) -> ParsedMarkdown<'_> {
    let lines: Vec<&str> = {
        let bytes = body_md.as_bytes();
        let mut v: Vec<&str> = Vec::with_capacity(bytes.len() / 64 + 1);
        let mut start = 0usize;
        while let Some(off) = memchr::memchr(b'\n', &bytes[start..]) {
            let end = start + off;
            let line = &body_md[start..end];
            v.push(line.strip_suffix('\r').unwrap_or(line));
            start = end + 1;
        }
        if start < bytes.len() {
            let line = &body_md[start..];
            v.push(line.strip_suffix('\r').unwrap_or(line));
        }
        v
    };
    let mut link_defs: FxHashSet<String> = FxHashSet::default();
    let mut raw_blocks: Vec<RawMdBlock<'_>> = Vec::new();
    let mut containers: Vec<MdContainer> = Vec::new();
    let mut active_leaf: Option<MdLeaf<'_>> = None;

    let mut line_idx = 0usize;
    while line_idx < lines.len() {
        let line = lines[line_idx];
        let mut cur = LineCursor::new(line);
        let matched = match_containers(&mut cur, &containers);

        // 1. Continue or exit an active fenced code block strictly according to container match.
        if let Some(MdLeaf::Fence { ch, len, indent, container_depth, .. }) = active_leaf {
            if matched == container_depth {
                let rest = cur.materialize_rest();
                if !cur.is_blank() && is_closing_fence(&rest, ch, len) {
                    flush_raw_leaf(&mut active_leaf, &mut raw_blocks, false);
                } else {
                    // CommonMark § 4.5: strip up to the opener's indent columns from each line.
                    let strip = cur.leading_cols().min(indent);
                    let _ = cur.consume_cols(strip);
                    let content = cur.materialize_rest();
                    if let Some(MdLeaf::Fence { ref mut code, .. }) = active_leaf {
                        if !cur.is_blank() {
                            code.push_str(&content);
                        }
                        code.push('\n');
                    }
                }
                line_idx += 1;
                continue;
            }
            // Dedented out of the fence's enclosing blockquote or list item: close the fence and
            // its unmatched containers, then reprocess the current line from the enclosing context.
            flush_raw_leaf(&mut active_leaf, &mut raw_blocks, false);
            containers.truncate(matched);
        }

        // 2. Continue or exit an active indented code block.
        if let Some(MdLeaf::IndentedCode { container_depth, .. }) = active_leaf {
            if matched == container_depth {
                if cur.is_blank() {
                    if let Some(MdLeaf::IndentedCode { ref mut pending_blanks, .. }) = active_leaf {
                        *pending_blanks += 1;
                    }
                    line_idx += 1;
                    continue;
                }
                if cur.consume_cols(4) {
                    let rest = cur.materialize_rest();
                    if let Some(MdLeaf::IndentedCode {
                        ref mut code, ref mut pending_blanks, ..
                    }) = active_leaf
                    {
                        for _ in 0..*pending_blanks {
                            code.push('\n');
                        }
                        *pending_blanks = 0;
                        code.push_str(&rest);
                        code.push('\n');
                    }
                    line_idx += 1;
                    continue;
                }
            }
            flush_raw_leaf(&mut active_leaf, &mut raw_blocks, false);
            containers.truncate(matched);
        }

        // 3. Continue or exit an active CommonMark § 4.6 HTML block (Types 1–7).
        if let Some(MdLeaf::HtmlBlock { kind, container_depth, .. }) = active_leaf {
            if matched == container_depth {
                if cur.is_blank() {
                    if kind.ends_on_blank_line() {
                        flush_raw_leaf(&mut active_leaf, &mut raw_blocks, true);
                        line_idx += 1;
                        continue;
                    }
                    // Types 1–5 continue across interior blank lines (e.g. `<pre>`, `<!--`).
                    if let Some(MdLeaf::HtmlBlock { ref mut lines, .. }) = active_leaf {
                        lines.push(Cow::Borrowed(""));
                    }
                    line_idx += 1;
                    continue;
                }
                // Consume ONLY existing container prefixes (already matched above) so a standalone
                // `>` closing a multiline HTML tag is never consumed as a new blockquote.
                let rest = cur.materialize_rest();
                let ends_now = html_block_ends_on_line(kind, &rest);
                if let Some(MdLeaf::HtmlBlock { ref mut lines, .. }) = active_leaf {
                    lines.push(rest);
                }
                if ends_now {
                    flush_raw_leaf(&mut active_leaf, &mut raw_blocks, false);
                }
                line_idx += 1;
                continue;
            }
            flush_raw_leaf(&mut active_leaf, &mut raw_blocks, false);
            containers.truncate(matched);
        }

        // 4. Blank lines terminate paragraphs and unquoted blockquotes, keeping list items open.
        if cur.is_blank() {
            flush_raw_leaf(&mut active_leaf, &mut raw_blocks, true);
            containers.truncate(matched);
            line_idx += 1;
            continue;
        }

        // 5. Defer truncating unmatched containers while a paragraph is active so a CommonMark
        //    lazy paragraph continuation keeps the paragraph's enclosing containers intact (e.g.
        //    so a subsequent indented fence or Setext underline stays inside the list item).
        //    When no paragraph is active, close unmatched containers immediately.
        let closed_list_marker = match containers.get(matched) {
            Some(&MdContainer::ListItem { marker, .. }) => Some((matched, marker)),
            _ => None,
        };
        let mut open_depth = matched;
        if !matches!(active_leaf, Some(MdLeaf::Paragraph { .. })) && matched < containers.len() {
            containers.truncate(matched);
        }

        // 6. Open any new container blocks (blockquotes and list items) relative to remaining
        //    indentation, respecting CommonMark thematic-break and Setext-underline precedence.
        let mut line_consumed = false;
        while open_depth < MAX_MD_CONTAINER_DEPTH {
            let interrupting_para = matches!(active_leaf, Some(MdLeaf::Paragraph { .. }));
            if cur.leading_cols() >= 4 {
                break;
            }
            if cur.consume_blockquote() {
                containers.truncate(open_depth);
                flush_raw_leaf(&mut active_leaf, &mut raw_blocks, false);
                containers.push(MdContainer::BlockQuote);
                open_depth = containers.len();
                continue;
            }

            let peek_rest = cur.materialize_rest();
            // CommonMark § 4.3: Setext heading underline (`===` / `---`) directly under a
            // paragraph in the same container is purely block-level (independent of inline
            // backticks), cannot be a lazy continuation, and takes precedence over thematic
            // breaks and list markers.
            if let Some(MdLeaf::Paragraph { container_depth, .. }) = active_leaf {
                if open_depth == container_depth {
                    if let Some(level) = parse_setext_underline(&peek_rest) {
                        if let Some(MdLeaf::Paragraph { lines: para_text, .. }) = active_leaf.take()
                        {
                            raw_blocks.push(RawMdBlock::Heading { level, text: para_text });
                        }
                        line_consumed = true;
                        break;
                    }
                }
            }

            // Thematic breaks (`---`, `***`, `- - -`) take precedence over list markers.
            // `is_horizontal_rule` filters all whitespace itself, so only its first
            // non-whitespace character can decide candidacy.
            if matches!(peek_rest.trim_start().chars().next(), Some('-' | '*' | '_'))
                && is_horizontal_rule(&peek_rest)
            {
                containers.truncate(open_depth);
                flush_raw_leaf(&mut active_leaf, &mut raw_blocks, false);
                line_consumed = true;
                break;
            }

            let sibling_marker =
                closed_list_marker.filter(|&(depth, _)| depth == open_depth).map(|(_, m)| m);
            if let Some((content_indent, marker)) =
                cur.consume_list_item(interrupting_para, sibling_marker)
            {
                containers.truncate(open_depth);
                flush_raw_leaf(&mut active_leaf, &mut raw_blocks, false);
                containers.push(MdContainer::ListItem { content_indent, marker });
                open_depth = containers.len();
                continue;
            }
            break;
        }
        if line_consumed {
            line_idx += 1;
            continue;
        }

        // 7. Classify the leaf block at `cur` relative to indentation remaining after containers.
        if cur.is_blank() {
            line_idx += 1;
            continue;
        }

        if active_leaf.is_none() && cur.leading_cols() >= 4 {
            let _ = cur.consume_cols(4);
            let rest = cur.materialize_rest();
            let mut code = String::with_capacity(rest.len() + 1);
            code.push_str(&rest);
            code.push('\n');
            active_leaf = Some(MdLeaf::IndentedCode {
                container_depth: containers.len(),
                code,
                pending_blanks: 0,
            });
            line_idx += 1;
            continue;
        }

        let rest = cur.materialize_rest();

        if let Some((ch, len, indent)) = parse_opening_fence(&rest) {
            containers.truncate(open_depth);
            flush_raw_leaf(&mut active_leaf, &mut raw_blocks, false);
            active_leaf = Some(MdLeaf::Fence {
                ch,
                len,
                indent,
                container_depth: containers.len(),
                code: String::new(),
            });
            line_idx += 1;
            continue;
        }

        let atx = match &rest {
            Cow::Borrowed(b) => parse_atx_heading(b).map(|(lvl, h)| (lvl, Cow::Borrowed(h))),
            Cow::Owned(s) => parse_atx_heading(s).map(|(lvl, h)| (lvl, Cow::Owned(h.to_owned()))),
        };
        if let Some((level, text)) = atx {
            containers.truncate(open_depth);
            flush_raw_leaf(&mut active_leaf, &mut raw_blocks, false);
            raw_blocks.push(RawMdBlock::Heading { level, text });
            line_idx += 1;
            continue;
        }

        // Multiline CommonMark § 4.7 link reference definitions (cannot interrupt a paragraph) are
        // collected across the whole document before Phase 2 HTML filtering.
        if active_leaf.is_none() {
            if let Some((label, consumed)) =
                try_consume_link_ref_def(&lines[line_idx..], &containers, &rest)
            {
                link_defs.insert(label);
                line_idx += consumed;
                continue;
            }
        }

        // CommonMark § 4.6 HTML blocks (Types 1–6 interrupt paragraphs; Type 7 only starts when
        // no paragraph is active).
        if let Some(kind) = parse_html_block_start(&rest, active_leaf.is_none()) {
            containers.truncate(open_depth);
            flush_raw_leaf(&mut active_leaf, &mut raw_blocks, false);
            let ends_now = html_block_ends_on_line(kind, &rest);
            active_leaf = Some(MdLeaf::HtmlBlock {
                kind,
                container_depth: containers.len(),
                lines: vec![rest],
            });
            if ends_now {
                flush_raw_leaf(&mut active_leaf, &mut raw_blocks, false);
            }
            line_idx += 1;
            continue;
        }

        if let Some(MdLeaf::Paragraph { ref mut lines, .. }) = active_leaf {
            let piece = rest.trim_start();
            let buf = lines.to_mut();
            if !buf.is_empty() {
                buf.push(' ');
            }
            buf.push_str(piece);
        } else {
            let piece_cow = match rest {
                Cow::Borrowed(b) => Cow::Borrowed(b.trim_start()),
                Cow::Owned(s) => {
                    let trimmed = s.trim_start();
                    if trimmed.len() == s.len() {
                        Cow::Owned(s)
                    } else {
                        Cow::Owned(trimmed.to_owned())
                    }
                }
            };
            active_leaf =
                Some(MdLeaf::Paragraph { container_depth: containers.len(), lines: piece_cow });
        }
        line_idx += 1;
    }

    flush_raw_leaf(&mut active_leaf, &mut raw_blocks, false);

    // Phase 2a: filter embedded HTML across all raw blocks with the complete `link_defs` table
    // so forward-referenced `[text][<script>]` labels stay opaque to HTML filtering while
    // block-level ignore subtrees still span blank lines cleanly.
    let mut blocks: Vec<MdBlock<'_>> = Vec::with_capacity(raw_blocks.len());
    let mut md_html = MdHtmlFilter::default();
    for raw in raw_blocks {
        match raw {
            RawMdBlock::Code(code) => {
                if !md_html.is_skipping() {
                    blocks.push(MdBlock::Code(code));
                }
            }
            RawMdBlock::HtmlBlock { kind, lines: html_lines } => {
                // CommonMark § 4.6 Types 3 (`<?...?>`), 4 (`<!A...>`), and 5 (`<![CDATA[...]]>`)
                // are opaque through their closing delimiter when not already inside a raw HTML
                // element or comment, so embedded tag-looking text like `<script>` cannot open
                // HTML elements across subsequent Markdown sections.
                let opaque_delim: Option<(usize, &[u8])> =
                    if !md_html.in_comment && md_html.raw_tag.is_none() {
                        match kind {
                            HtmlBlockKind::Type3 => Some((1, b"?>")),
                            HtmlBlockKind::Type4 => Some((2, b">")),
                            HtmlBlockKind::Type5 => Some((9, b"]]>")),
                            _ => None,
                        }
                    } else {
                        None
                    };
                if let Some((first_skip, closer)) = opaque_delim {
                    let mut closed = false;
                    for (idx, hline) in html_lines.into_iter().enumerate() {
                        if closed {
                            let out = md_html.process_line_parts(&hline, true, &link_defs);
                            emit_md_html_output(out, true, &mut blocks);
                            continue;
                        }
                        let search_from = if idx == 0 {
                            let lead = hline.len() - strip_up_to_3_spaces(&hline).len();
                            (lead + first_skip).min(hline.len())
                        } else {
                            0
                        };
                        if let Some(off) = find_bytes(&hline.as_bytes()[search_from..], closer) {
                            closed = true;
                            let after = &hline[search_from + off + closer.len()..];
                            if !after.is_empty() {
                                let out = md_html.process_line_parts(after, true, &link_defs);
                                emit_md_html_output(out, true, &mut blocks);
                            }
                        }
                    }
                } else {
                    for hline in html_lines {
                        let out = md_html.process_line_parts(&hline, true, &link_defs);
                        emit_md_html_output(out, true, &mut blocks);
                    }
                }
                md_html.abort_pending_tag(&mut blocks);
            }
            RawMdBlock::Heading { level, text } => {
                if !md_html.is_active() && memchr::memchr(b'<', text.as_bytes()).is_none() {
                    if !text.trim().is_empty() {
                        blocks.push(MdBlock::Heading { level, text });
                    }
                } else if md_html.is_active() {
                    let mut out = md_html.process_line_parts(&text, false, &link_defs);
                    if let Some(literal) = md_html.take_aborted_pending_literal() {
                        out.prose.push_str(&literal);
                    }
                    emit_md_html_output(out, false, &mut blocks);
                } else {
                    let out = md_html.process_line_parts(&text, false, &link_defs);
                    let mut heading_text = out.prose;
                    if let Some(literal) = md_html.take_aborted_pending_literal() {
                        heading_text.push_str(&literal);
                    }
                    if !out.code.is_empty() {
                        blocks.push(MdBlock::Code(out.code));
                    }
                    if !heading_text.trim().is_empty() {
                        blocks.push(MdBlock::Heading { level, text: Cow::Owned(heading_text) });
                    }
                }
            }
            RawMdBlock::Paragraph(text) => {
                if !md_html.is_active() && memchr::memchr(b'<', text.as_bytes()).is_none() {
                    if !text.trim().is_empty() {
                        blocks.push(MdBlock::Paragraph(text));
                    }
                } else {
                    let mut out = md_html.process_line_parts(&text, false, &link_defs);
                    if let Some(literal) = md_html.take_aborted_pending_literal() {
                        out.prose.push_str(&literal);
                    }
                    emit_md_html_output(out, false, &mut blocks);
                }
            }
        }
    }
    md_html.finish(&mut blocks);

    ParsedMarkdown { link_defs, blocks }
}

#[cfg(test)]
fn stream_markdown_docs(
    raw: &str,
    page_url: &str,
    fallback_title: &str,
    split_sections: bool,
    on_doc: &mut impl FnMut(SiteDoc) -> io::Result<()>,
) -> io::Result<()> {
    let mut scratch = MdInlineScratch::default();
    stream_markdown_docs_with_scratch(
        raw,
        page_url,
        fallback_title,
        split_sections,
        &mut scratch,
        on_doc,
    )
}

fn stream_markdown_docs_with_scratch(
    raw: &str,
    page_url: &str,
    fallback_title: &str,
    split_sections: bool,
    scratch: &mut MdInlineScratch,
    on_doc: &mut impl FnMut(SiteDoc) -> io::Result<()>,
) -> io::Result<()> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let (fm_title, fm_description, body_md) = parse_frontmatter(raw);
    let parsed = parse_markdown_blocks(body_md);
    let mut heading_buf = String::new();
    // Stripped inline text for one heading/paragraph, collapsed in a single
    // `append_collapsed_ws` pass over the whole text instead of per emitted chunk
    // (collapsing is a streaming fold, so both forms produce identical output).
    let mut strip_buf = String::new();

    let page_title = if fm_title.is_empty() {
        let mut found = None;
        for block in &parsed.blocks {
            if let MdBlock::Heading { level: 1, text } = block {
                heading_buf.clear();
                let mut pending_ws = false;
                strip_buf.clear();
                strip_inline_markdown_into(text, &parsed.link_defs, scratch, |chunk| {
                    strip_buf.push_str(chunk);
                });
                append_collapsed_ws(&mut heading_buf, &mut pending_ws, &strip_buf);
                if !heading_buf.is_empty() {
                    found = Some(heading_buf.clone());
                    break;
                }
            }
        }
        found.unwrap_or_else(|| fallback_title.to_owned())
    } else {
        fm_title
    };

    let mut emitter =
        PageEmitter::new(page_url, &page_title, &fm_description, split_sections, on_doc);
    let mut current = SectionDraft::default();
    let mut slugs = SlugAllocator::default();
    let mut slug_buf = String::new();

    for block in parsed.blocks {
        match block {
            MdBlock::Code(code) => {
                push_code_sep(&mut current.code);
                current.code.push_str(&code);
            }
            MdBlock::Heading { level, text } => {
                heading_buf.clear();
                let mut pending_ws = false;
                strip_buf.clear();
                strip_inline_markdown_into(&text, &parsed.link_defs, scratch, |chunk| {
                    strip_buf.push_str(chunk);
                });
                append_collapsed_ws(&mut heading_buf, &mut pending_ws, &strip_buf);
                if heading_buf.is_empty() {
                    continue;
                }
                // Allocate & reserve every heading's GitHub slug ONCE in rendered order across all
                // levels (H1..H6) only when section splitting is enabled, so `# Setup` + `## Setup`
                // produces `#setup-1` and `--no-sections` avoids slug work altogether.
                let slug = if split_sections {
                    github_slug_into(&heading_buf, &mut slug_buf);
                    Some(slugs.allocate(&slug_buf))
                } else {
                    None
                };
                if level == 1 {
                    if heading_buf != page_title {
                        current.push_body_sep();
                        current.push_body(&heading_buf);
                    }
                    continue;
                }
                if let Some(slug) = slug.filter(|_| level == 2 || level == 3) {
                    emitter.emit_draft(std::mem::take(&mut current), true)?;
                    current.anchor = Some(SectionAnchor::PreallocatedSlug(slug));
                    current.section.clone_from(&heading_buf);
                    continue;
                }
                current.push_body_sep();
                current.push_body(&heading_buf);
            }
            MdBlock::HtmlText(text) => {
                current.push_body_sep();
                current.push_body(&text);
            }
            MdBlock::Paragraph(text) => {
                current.push_body_sep();
                strip_buf.clear();
                strip_inline_markdown_into(&text, &parsed.link_defs, scratch, |chunk| {
                    strip_buf.push_str(chunk);
                });
                append_collapsed_ws(&mut current.body, &mut current.body_pending_ws, &strip_buf);
            }
        }
    }

    emitter.finish(current)
}

#[cfg(test)]
fn extract_markdown(
    raw: &str,
    page_url: &str,
    fallback_title: &str,
    split_sections: bool,
) -> Vec<SiteDoc> {
    let mut docs = Vec::new();
    stream_markdown_docs(raw, page_url, fallback_title, split_sections, &mut |doc| {
        docs.push(doc);
        Ok(())
    })
    .unwrap();
    docs
}

/// Returns `true` if `raw` is a YAML block scalar header (`|`, `|-`, `|+`, `>`, `>-`, `>+`,
/// with optional explicit indentation digit and optional `# comment`).
fn is_yaml_block_indicator(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some(first) = trimmed.as_bytes().first() else {
        return false;
    };
    if !matches!(first, b'|' | b'>') {
        return false;
    }
    let after = &trimmed[1..];
    let header = match after.find([' ', '\t']) {
        Some(ws) => {
            let rest = after[ws..].trim_start();
            if !rest.is_empty() && !rest.starts_with('#') {
                return false;
            }
            &after[..ws]
        }
        None => after,
    };
    let mut saw_chomp = false;
    let mut saw_indent = false;
    for b in header.bytes() {
        if matches!(b, b'-' | b'+') && !saw_chomp {
            saw_chomp = true;
        } else if (b'1'..=b'9').contains(&b) && !saw_indent {
            saw_indent = true;
        } else {
            return false;
        }
    }
    true
}

/// Reads an indented YAML block scalar starting at `pos` inside `input`, returning
/// `(collapsed_text, next_pos_at_first_non_indented_line)`.
fn read_yaml_block_scalar(input: &str, mut pos: usize) -> (String, usize) {
    let mut lines: Vec<&str> = Vec::new();
    let mut block_indent: Option<usize> = None;

    while pos <= input.len() {
        let rest = &input[pos..];
        let (line_len, next_pos) = match rest.find('\n') {
            Some(nl) => (nl, pos + nl + 1),
            None => (rest.len(), input.len() + 1),
        };
        let line = rest[..line_len].strip_suffix('\r').unwrap_or(&rest[..line_len]);
        let trimmed_end = line.trim_end_matches([' ', '\t']);
        if trimmed_end == "---" || trimmed_end == "..." {
            break;
        }
        if line.trim().is_empty() {
            lines.push("");
            pos = next_pos;
            continue;
        }
        let indent = line.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
        if indent == 0 {
            break;
        }
        let base = *block_indent.get_or_insert(indent);
        let strip = indent.min(base);
        lines.push(&line[strip..]);
        pos = next_pos;
    }

    let mut combined = String::new();
    for line in lines {
        let piece = line.trim();
        if !piece.is_empty() {
            push_word_sep(&mut combined);
            combined.push_str(piece);
        }
    }
    (collapse_ws(&combined), pos)
}

/// Incremental O(N) tracker for whether a single- or double-quoted YAML flow scalar has closed,
/// avoiding quadratic rescanning of earlier continuation lines on long wrapped frontmatter values.
struct YamlQuoteTracker {
    quote: u8,
    in_escape: bool,
    closed: bool,
    malformed: bool,
}

impl YamlQuoteTracker {
    fn new(quote: u8) -> Self {
        Self { quote, in_escape: false, closed: false, malformed: false }
    }

    fn feed(&mut self, piece: &str) -> bool {
        if self.closed || self.malformed {
            return self.closed;
        }
        if self.quote == b'"' {
            for (idx, c) in piece.char_indices() {
                if self.in_escape {
                    self.in_escape = false;
                } else if c == '\\' {
                    self.in_escape = true;
                } else if c == '"' {
                    let tail = piece[idx + 1..].trim_start();
                    if tail.is_empty() || tail.starts_with('#') {
                        self.closed = true;
                    } else {
                        self.malformed = true;
                    }
                    return self.closed;
                }
            }
        } else {
            let mut chars = piece.char_indices().peekable();
            while let Some((idx, c)) = chars.next() {
                if c == '\'' {
                    if chars.peek().is_some_and(|&(_, next)| next == '\'') {
                        let _ = chars.next();
                    } else {
                        let tail = piece[idx + 1..].trim_start();
                        if tail.is_empty() || tail.starts_with('#') {
                            self.closed = true;
                        } else {
                            self.malformed = true;
                        }
                        return self.closed;
                    }
                }
            }
        }
        false
    }
}

/// Returns `true` if a plain (unquoted) YAML line ends with a `# ...` comment.
fn yaml_plain_has_comment(v: &str) -> bool {
    if v.starts_with('#') {
        return true;
    }
    let bytes = v.as_bytes();
    (1..bytes.len()).any(|i| bytes[i] == b'#' && matches!(bytes[i - 1], b' ' | b'\t'))
}

/// Reads a single-line or wrapped (indented continuation) YAML plain or quoted scalar for `title`
/// or `description`, stopping at the next top-level key or document delimiter (`---` / `...`).
fn read_yaml_flow_scalar(first_val: &str, input: &str, mut pos: usize) -> (String, usize) {
    let first_trimmed = first_val.trim();
    let mut quote_tracker =
        if let Some(q @ (b'"' | b'\'')) = first_trimmed.as_bytes().first().copied() {
            let mut tracker = YamlQuoteTracker::new(q);
            if tracker.feed(&first_trimmed[1..]) {
                return (collapse_ws(&unquote_yaml_scalar(first_trimmed)), pos);
            }
            Some(tracker)
        } else {
            if yaml_plain_has_comment(first_trimmed) {
                return (collapse_ws(&unquote_yaml_scalar(first_trimmed)), pos);
            }
            None
        };

    let mut raw = first_trimmed.to_owned();
    let mut scan_pos = pos;
    while scan_pos <= input.len() {
        let rest = &input[scan_pos..];
        let (line_len, next_pos) = match rest.find('\n') {
            Some(nl) => (nl, scan_pos + nl + 1),
            None => (rest.len(), input.len() + 1),
        };
        let line = rest[..line_len].strip_suffix('\r').unwrap_or(&rest[..line_len]);
        let trimmed_end = line.trim_end_matches([' ', '\t']);
        if trimmed_end == "---" || trimmed_end == "..." {
            break;
        }
        if line.trim().is_empty() {
            scan_pos = next_pos;
            continue;
        }
        if !line.starts_with([' ', '\t']) {
            break;
        }
        let piece = line.trim();
        if !raw.is_empty() {
            raw.push(' ');
            if let Some(ref mut tracker) = quote_tracker {
                tracker.in_escape = false;
            }
        }
        raw.push_str(piece);
        pos = next_pos;
        scan_pos = next_pos;
        if let Some(ref mut tracker) = quote_tracker {
            if tracker.feed(piece) {
                break;
            }
        } else if yaml_plain_has_comment(piece) {
            break;
        }
    }

    (collapse_ws(&unquote_yaml_scalar(&raw)), pos)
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
                if (key == "title" && title.is_empty())
                    || (key == "description" && description.is_empty())
                {
                    let (value, advanced) = if is_yaml_block_indicator(v) {
                        read_yaml_block_scalar(input, next_pos)
                    } else {
                        read_yaml_flow_scalar(v, input, next_pos)
                    };
                    if key == "title" {
                        title = value;
                    } else {
                        description = value;
                    }
                    pos = advanced;
                    continue;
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
    if let Some(rest) = v.strip_prefix('"') {
        let mut out = String::with_capacity(rest.len());
        let mut chars = rest.char_indices();
        while let Some((idx, c)) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some((_, 'n' | 't')) => out.push(' '),
                    Some((_, other)) => out.push(other),
                    None => out.push('\\'),
                }
            } else if c == '"' {
                let tail = rest[idx + 1..].trim_start();
                if tail.is_empty() || tail.starts_with('#') {
                    return out;
                }
                break;
            } else {
                out.push(c);
            }
        }
    } else if let Some(rest) = v.strip_prefix('\'') {
        let mut out = String::with_capacity(rest.len());
        let mut chars = rest.char_indices().peekable();
        while let Some((idx, c)) = chars.next() {
            if c == '\'' {
                if chars.peek().is_some_and(|&(_, next)| next == '\'') {
                    let _ = chars.next();
                    out.push('\'');
                } else {
                    let tail = rest[idx + 1..].trim_start();
                    if tail.is_empty() || tail.starts_with('#') {
                        return out;
                    }
                    break;
                }
            } else {
                out.push(c);
            }
        }
    }

    // Plain (unquoted) YAML scalar: strip `# ...` comment when preceded by whitespace (or at start),
    // preserving `#` inside tokens such as `C#`.
    if v.starts_with('#') {
        return String::new();
    }
    let bytes = v.as_bytes();
    for i in 1..bytes.len() {
        if bytes[i] == b'#' && matches!(bytes[i - 1], b' ' | b'\t') {
            return v[..i].trim_end().to_owned();
        }
    }
    v.to_owned()
}

fn parse_opening_fence(line: &str) -> Option<(u8, usize, usize)> {
    let indent = line.bytes().take(3).take_while(|&b| b == b' ').count();
    let trimmed = &line[indent..];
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
    Some((first, len, indent))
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

fn normalize_link_label(raw: &str) -> String {
    collapse_ws(raw).to_lowercase()
}

/// Maps each backtick run's start byte index to `(close_start, close_end)` of the immediately
/// following backtick run of the exact same length, in strictly O(N) time and space, reusing
/// caller-provided scratch collections.
fn precompute_backtick_spans_into(
    bytes: &[u8],
    runs: &mut Vec<(usize, usize)>,
    next_of_len: &mut FxHashMap<usize, usize>,
    spans: &mut FxHashMap<usize, (usize, usize)>,
) {
    runs.clear();
    next_of_len.clear();
    spans.clear();
    let mut i = 0usize;
    while let Some(off) = memchr::memchr(b'`', &bytes[i..]) {
        let start = i + off;
        i = start + 1;
        while i < bytes.len() && bytes[i] == b'`' {
            i += 1;
        }
        runs.push((start, i - start));
    }
    for &(start, len) in runs.iter().rev() {
        if let Some(&close_start) = next_of_len.get(&len) {
            spans.insert(start, (close_start, close_start + len));
        }
        next_of_len.insert(len, start);
    }
}

fn precompute_backtick_spans_bytes(bytes: &[u8]) -> FxHashMap<usize, (usize, usize)> {
    let mut runs = Vec::new();
    let mut next_of_len = FxHashMap::default();
    let mut spans = FxHashMap::default();
    precompute_backtick_spans_into(bytes, &mut runs, &mut next_of_len, &mut spans);
    spans
}

/// Strips HTML comments (`<!-- ... -->`, including multi-line comments) from a Markdown line
/// while leaving inline backtick code spans (such as `` `<!-- example -->` ``) intact, in O(N).
#[cfg(test)]
fn strip_md_html_comments(line: &str, in_comment: &mut bool) -> String {
    let mut filter = MdHtmlFilter { in_comment: *in_comment, ..MdHtmlFilter::default() };
    let out = filter.process_line(line).into_owned();
    *in_comment = filter.in_comment;
    out
}

const TRIG_BACKSLASH: u8 = 1 << 0;
const TRIG_BACKTICK: u8 = 1 << 1;
const TRIG_BRACKET: u8 = 1 << 2;
const TRIG_DELIM: u8 = 1 << 3;
const TRIG_AMP: u8 = 1 << 4;

const fn build_pass2_special() -> [bool; 256] {
    let mut t = [false; 256];
    t[b'\\' as usize] = true;
    t[b'`' as usize] = true;
    t[b'!' as usize] = true;
    t[b'[' as usize] = true;
    t[b']' as usize] = true;
    t[b'*' as usize] = true;
    t[b'_' as usize] = true;
    t[b'~' as usize] = true;
    t
}

static PASS2_SPECIAL: [bool; 256] = build_pass2_special();

/// Reusable scratch buffers for zero-allocation UTF-8 inline Markdown stripping across paragraphs,
/// headings, and pages within each sequential or Rayon worker thread.
#[derive(Default)]
struct MdInlineScratch {
    backtick_runs: Vec<(usize, usize)>,
    next_tick_of_len: FxHashMap<usize, usize>,
    raw_code_spans: FxHashMap<usize, (usize, usize)>,
    /// `(start, end, after)` sorted by `start` (inserted in scan order).
    code_spans: Vec<(usize, usize, usize)>,
    tail_index: InlineTailIndex,
    bracket_stack: Vec<BracketFrame>,
    close_bracket: FxHashMap<usize, (usize, bool)>,
    link_tails: FxHashMap<usize, (usize, usize)>,
    skip_at: FxHashMap<usize, usize>,
    star_openers: Vec<DelimRun>,
    under_openers: Vec<DelimRun>,
    tilde_openers: Vec<usize>,
    strip_bits: Vec<u64>,
    prose: String,
    ref_label_buf: String,
}

/// Forward-only cursor over `(start, mid, end)` spans sorted by start. `get` peeks: it
/// skips spans starting before `key` and returns the span at `key` without consuming it,
/// so repeated queries at the same key (the `!` then `[` of an image link) both hit. The
/// index only moves forward across a pass, keeping lookups amortized O(1) per span.
struct SpanCursor<'a> {
    spans: &'a [(usize, usize, usize)],
    idx: usize,
}

impl<'a> SpanCursor<'a> {
    fn new(spans: &'a [(usize, usize, usize)]) -> Self {
        Self { spans, idx: 0 }
    }

    #[inline]
    fn get(&mut self, key: usize) -> Option<(usize, usize)> {
        while self.idx < self.spans.len() && self.spans[self.idx].0 < key {
            self.idx += 1;
        }
        self.spans.get(self.idx).filter(|e| e.0 == key).map(|e| (e.1, e.2))
    }
}

fn probe_backslash(s: &[u8]) -> Option<usize> {
    memchr::memchr(b'\\', s)
}

fn probe_backslash_backtick(s: &[u8]) -> Option<usize> {
    memchr::memchr2(b'\\', b'`', s)
}

fn probe_open_bracket(s: &[u8]) -> Option<usize> {
    memchr::memchr(b'[', s)
}

fn probe_close_bracket(s: &[u8]) -> Option<usize> {
    memchr::memchr(b']', s)
}

fn probe_brackets_bang(s: &[u8]) -> Option<usize> {
    memchr::memchr3(b'[', b']', b'!', s)
}

fn probe_trio(s: &[u8]) -> Option<usize> {
    memchr::memchr3(b'\\', b'`', b'[', s)
}

fn probe_delims(s: &[u8]) -> Option<usize> {
    memchr::memchr3(b'*', b'_', b'~', s)
}

/// One jump probe's cached next hit: `Some(Some(pos))` is the next hit at `pos`,
/// `Some(None)` means the suffix is exhausted (never rescanned), and `None` means not
/// yet computed. A cached hit behind the scan position is recomputed forward from
/// there, so each probe scans every byte at most once across a whole pass.
type ProbeCache = Option<Option<usize>>;

#[inline]
fn cached_next(
    cache: &mut ProbeCache,
    bytes: &[u8],
    from: usize,
    probe: fn(&[u8]) -> Option<usize>,
) -> Option<usize> {
    match cache {
        Some(Some(pos)) if *pos >= from => return Some(*pos),
        Some(None) => return None,
        _ => {}
    }
    let hit = probe(&bytes[from..]).map(|off| from + off);
    *cache = Some(hit);
    hit
}

struct DelimRun {
    end: usize,
    rem: usize,
}

#[derive(Clone, Copy)]
struct BracketFrame {
    open: usize,
    has_inner_bracket: bool,
}

#[inline]
fn prev_char(input: &str, byte_idx: usize) -> Option<char> {
    if byte_idx == 0 {
        return None;
    }
    let prev = input.as_bytes()[byte_idx - 1];
    if prev < 0x80 {
        Some(char::from(prev))
    } else {
        input[..byte_idx].chars().next_back()
    }
}

#[inline]
fn next_char(input: &str, byte_idx: usize) -> Option<char> {
    let bytes = input.as_bytes();
    let &b = bytes.get(byte_idx)?;
    if b < 0x80 {
        Some(char::from(b))
    } else {
        input[byte_idx..].chars().next()
    }
}

#[inline]
fn is_delim_ws(c: Option<char>) -> bool {
    c.is_none_or(char::is_whitespace)
}

#[inline]
fn is_delim_punct(c: Option<char>) -> bool {
    c.is_some_and(|ch| ch.is_ascii_punctuation() || (!ch.is_alphanumeric() && !ch.is_whitespace()))
}

#[inline]
fn set_strip_bit(bits: &mut [u64], idx: usize) {
    bits[idx >> 6] |= 1u64 << (idx & 63);
}

#[inline]
fn has_strip_bit(bits: &[u64], idx: usize) -> bool {
    ((bits[idx >> 6] >> (idx & 63)) & 1) != 0
}

fn match_delim_stack(
    stack: &mut Vec<DelimRun>,
    mut close_pos: usize,
    mut rem: usize,
    strip_bits: &mut [u64],
    any_stripped: &mut bool,
) -> usize {
    while rem > 0 {
        let Some(top) = stack.last_mut() else {
            break;
        };
        let take = top.rem.min(rem).min(2);
        let open_start = top.end - take;
        for idx in open_start..top.end {
            set_strip_bit(strip_bits, idx);
        }
        for idx in close_pos..close_pos + take {
            set_strip_bit(strip_bits, idx);
        }
        *any_stripped = true;
        top.end -= take;
        top.rem -= take;
        close_pos += take;
        rem -= take;
        if top.rem == 0 {
            stack.pop();
        }
    }
    rem
}

/// Trigger presence bits for `bytes` via `memchr` probes (each stops at its first hit), instead
/// of a scalar per-byte table scan.
#[inline]
fn inline_trigger_flags(bytes: &[u8]) -> u8 {
    let mut flags = 0u8;
    if memchr::memchr(b'\\', bytes).is_some() {
        flags |= TRIG_BACKSLASH;
    }
    if memchr::memchr(b'`', bytes).is_some() {
        flags |= TRIG_BACKTICK;
    }
    if memchr::memchr(b'[', bytes).is_some() {
        flags |= TRIG_BRACKET;
    }
    if memchr::memchr3(b'*', b'_', b'~', bytes).is_some() {
        flags |= TRIG_DELIM;
    }
    if memchr::memchr(b'&', bytes).is_some() {
        flags |= TRIG_AMP;
    }
    flags
}

#[cfg(test)]
fn strip_inline_markdown(input: &str) -> String {
    strip_inline_markdown_with_refs(input, &FxHashSet::default()).into_owned()
}

#[cfg(test)]
fn strip_inline_markdown_with_refs<'a>(
    input: &'a str,
    link_defs: &FxHashSet<String>,
) -> Cow<'a, str> {
    let flags = inline_trigger_flags(input.as_bytes());
    if flags == 0 {
        return Cow::Borrowed(input);
    }
    let mut scratch = MdInlineScratch::default();
    let mut out = String::with_capacity(input.len());
    strip_inline_markdown_into(input, link_defs, &mut scratch, |chunk| out.push_str(chunk));
    Cow::Owned(out)
}

/// Linear-time UTF-8 inline Markdown stripper (`[text](url)`, defined `[text][ref]`,
/// `![alt](url)`, `` `code` ``, `**bold**`, `*em*`, `_em_`, `__bold__`, `~~strike~~`, and
/// backslash escapes) that preserves unmatched literal punctuation (`2 * 3`, `foo__bar`,
/// `page_url`, `[Guide](two words)`), keeps escaped punctuation (such as `\&copy;`) and inline
/// code spans literal, never allocates `Vec<char>`, reuses scratch buffers, and streams output
/// chunks directly into `emit` (allowing zero-copy single-pass whitespace collapse).
fn strip_inline_markdown_into<F: FnMut(&str)>(
    input: &str,
    link_defs: &FxHashSet<String>,
    scratch: &mut MdInlineScratch,
    mut emit: F,
) {
    let bytes = input.as_bytes();
    let flags = inline_trigger_flags(bytes);
    if flags == 0 {
        emit(input);
        return;
    }
    if flags == TRIG_AMP {
        emit(&decode_html_entities(input));
        return;
    }

    let has_backslash = (flags & TRIG_BACKSLASH) != 0;
    let has_backtick = (flags & TRIG_BACKTICK) != 0;
    let has_bracket = (flags & TRIG_BRACKET) != 0;
    let has_delim = (flags & TRIG_DELIM) != 0;
    let has_amp = (flags & TRIG_AMP) != 0;

    scratch.code_spans.clear();
    scratch.link_tails.clear();

    // Pass 1: backtick code spans & validated inline/reference link boundaries (strictly O(N)).
    if has_backtick || has_bracket {
        if has_backtick {
            precompute_backtick_spans_into(
                bytes,
                &mut scratch.backtick_runs,
                &mut scratch.next_tick_of_len,
                &mut scratch.raw_code_spans,
            );
        }
        let has_tail_index = has_bracket && scratch.tail_index.build_into(bytes);
        let need_refs = has_bracket && !link_defs.is_empty();
        scratch.bracket_stack.clear();
        if need_refs {
            scratch.close_bracket.clear();
        }

        let mut probe_bs: ProbeCache = None;
        let mut probe_open: ProbeCache = None;
        let mut probe_trio_cache: ProbeCache = None;
        let mut probe_close: ProbeCache = None;
        let mut i = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if i + 1 < bytes.len() => {
                    if bytes[i + 1] < 0x80 {
                        i += 2;
                    } else {
                        i += 1 + input[i + 1..].chars().next().map_or(0, char::len_utf8);
                    }
                }
                b'`' if has_backtick => {
                    if let Some(&(end, after)) = scratch.raw_code_spans.get(&i) {
                        scratch.code_spans.push((i, end, after));
                        i = after;
                    } else {
                        while i < bytes.len() && bytes[i] == b'`' {
                            i += 1;
                        }
                    }
                }
                b'[' if has_bracket => {
                    if let Some(parent) = scratch.bracket_stack.last_mut() {
                        parent.has_inner_bracket = true;
                    }
                    scratch.bracket_stack.push(BracketFrame { open: i, has_inner_bracket: false });
                    i += 1;
                }
                b']' if has_bracket => {
                    if let Some(frame) = scratch.bracket_stack.pop() {
                        if need_refs {
                            scratch.close_bracket.insert(frame.open, (i, frame.has_inner_bracket));
                        }
                        if has_tail_index && bytes.get(i + 1) == Some(&b'(') {
                            if let Some(tail_end) =
                                parse_inline_link_tail(bytes, i + 1, &scratch.tail_index)
                            {
                                scratch.link_tails.insert(frame.open, (i, tail_end));
                                i = tail_end;
                                continue;
                            }
                        }
                    }
                    i += 1;
                }
                _ => {
                    i += 1;
                    // Cached probes: each scans its suffix at most once across the pass.
                    // A `]` with no open bracket changes nothing, so it need not stop the jump.
                    let mut next = bytes.len();
                    if !has_backtick && !has_backslash {
                        if let Some(p) = cached_next(&mut probe_open, bytes, i, probe_open_bracket)
                        {
                            next = next.min(p);
                        }
                    } else if !has_bracket {
                        if let Some(p) =
                            cached_next(&mut probe_bs, bytes, i, probe_backslash_backtick)
                        {
                            next = next.min(p);
                        }
                    } else if let Some(p) = cached_next(&mut probe_trio_cache, bytes, i, probe_trio)
                    {
                        next = next.min(p);
                    }
                    if has_bracket && !scratch.bracket_stack.is_empty() {
                        if let Some(p) =
                            cached_next(&mut probe_close, bytes, i, probe_close_bracket)
                        {
                            next = next.min(p);
                        }
                    }
                    i = next;
                }
            }
        }

        // Resolve defined reference links (`[text][ref]`, `[label][]`, shortcut `[label]`) once
        // for brackets that did not already parse as a valid inline `[text](...)` link.
        if need_refs {
            for (&open, &(close, has_inner)) in &scratch.close_bracket {
                if scratch.link_tails.contains_key(&open) {
                    continue;
                }
                let next = close + 1;
                if next < bytes.len() && bytes[next] == b'[' {
                    if let Some(&(end, ref_has_inner)) = scratch.close_bracket.get(&next) {
                        if end == next + 1 {
                            if !has_inner
                                && matches_defined_ref_label_buf(
                                    &input[open + 1..close],
                                    link_defs,
                                    &mut scratch.ref_label_buf,
                                )
                            {
                                scratch.link_tails.insert(open, (close, end + 1));
                            }
                        } else if !ref_has_inner
                            && matches_defined_ref_label_buf(
                                &input[next + 1..end],
                                link_defs,
                                &mut scratch.ref_label_buf,
                            )
                        {
                            scratch.link_tails.insert(open, (close, end + 1));
                        }
                        continue;
                    }
                }
                if !has_inner
                    && matches_defined_ref_label_buf(
                        &input[open + 1..close],
                        link_defs,
                        &mut scratch.ref_label_buf,
                    )
                {
                    scratch.link_tails.insert(open, (close, close + 1));
                }
            }
        }
    }

    let has_code_spans = !scratch.code_spans.is_empty();
    let has_link_tails = !scratch.link_tails.is_empty();

    // Pass 2: match emphasis/strikethrough delimiters while skipping code spans and validated link
    // tails (`(url "title")` / `[ref]`) so punctuation inside URLs/titles never pairs with prose.
    let mut any_stripped = false;
    let strip_words = if has_delim { bytes.len().div_ceil(64) } else { 0 };
    if has_delim {
        if scratch.strip_bits.len() < strip_words {
            scratch.strip_bits.resize(strip_words, 0);
        }
        scratch.skip_at.clear();
        scratch.star_openers.clear();
        scratch.under_openers.clear();
        scratch.tilde_openers.clear();

        let simple_delim_scan = !has_code_spans && !has_link_tails && !has_backslash;
        let mut code_cursor = SpanCursor::new(&scratch.code_spans);
        let probe_a: fn(&[u8]) -> Option<usize> =
            if has_code_spans { probe_backslash_backtick } else { probe_backslash };
        let mut cache_a: ProbeCache = None;
        let mut cache_b: ProbeCache = None;
        let mut cache_c: ProbeCache = None;
        let mut i = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b']' if !scratch.skip_at.is_empty() => {
                    if let Some(&jump_to) = scratch.skip_at.get(&i) {
                        i = jump_to;
                    } else {
                        i += 1;
                    }
                }
                b'\\' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() => {
                    i += 2;
                }
                b'`' if has_code_spans => {
                    if let Some((_, after)) = code_cursor.get(i) {
                        i = after;
                    } else {
                        while i < bytes.len() && bytes[i] == b'`' {
                            i += 1;
                        }
                    }
                }
                b'!' if has_link_tails && bytes.get(i + 1) == Some(&b'[') => {
                    if let Some(&(close, after)) = scratch.link_tails.get(&(i + 1)) {
                        scratch.skip_at.insert(close, after);
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                b'[' if has_link_tails => {
                    if let Some(&(close, after)) = scratch.link_tails.get(&i) {
                        scratch.skip_at.insert(close, after);
                    }
                    i += 1;
                }
                ch @ (b'*' | b'_' | b'~') => {
                    let start = i;
                    i += 1;
                    while i < bytes.len() && bytes[i] == ch {
                        i += 1;
                    }
                    let run_len = i - start;
                    let before = prev_char(input, start);
                    let after = next_char(input, i);
                    let left_flanking = !is_delim_ws(after)
                        && (!is_delim_punct(after)
                            || is_delim_ws(before)
                            || is_delim_punct(before));
                    let right_flanking = !is_delim_ws(before)
                        && (!is_delim_punct(before) || is_delim_ws(after) || is_delim_punct(after));

                    match ch {
                        b'*' => {
                            let rem = if right_flanking {
                                match_delim_stack(
                                    &mut scratch.star_openers,
                                    start,
                                    run_len,
                                    &mut scratch.strip_bits[..strip_words],
                                    &mut any_stripped,
                                )
                            } else {
                                run_len
                            };
                            if left_flanking && rem > 0 {
                                scratch.star_openers.push(DelimRun { end: i, rem });
                            }
                        }
                        b'_' => {
                            let can_open =
                                left_flanking && (!right_flanking || is_delim_punct(before));
                            let can_close =
                                right_flanking && (!left_flanking || is_delim_punct(after));
                            let rem = if can_close {
                                match_delim_stack(
                                    &mut scratch.under_openers,
                                    start,
                                    run_len,
                                    &mut scratch.strip_bits[..strip_words],
                                    &mut any_stripped,
                                )
                            } else {
                                run_len
                            };
                            if can_open && rem > 0 {
                                scratch.under_openers.push(DelimRun { end: i, rem });
                            }
                        }
                        b'~' if run_len == 2 => {
                            if right_flanking {
                                if let Some(open) = scratch.tilde_openers.pop() {
                                    let bits = &mut scratch.strip_bits[..strip_words];
                                    set_strip_bit(bits, open);
                                    set_strip_bit(bits, open + 1);
                                    set_strip_bit(bits, start);
                                    set_strip_bit(bits, start + 1);
                                    any_stripped = true;
                                    continue;
                                }
                            }
                            if left_flanking {
                                scratch.tilde_openers.push(start);
                            }
                        }
                        _ => {}
                    }
                }
                _ => {
                    i += 1;
                    if simple_delim_scan {
                        i = memchr::memchr3(b'*', b'_', b'~', &bytes[i..])
                            .map_or(bytes.len(), |off| i + off);
                    } else if !has_code_spans && !has_link_tails {
                        // Only backslash escapes and delimiters need arm processing here; the
                        // code-span/link arms are inactive without their maps.
                        let mut next = bytes.len();
                        if let Some(p) = cached_next(&mut cache_a, bytes, i, probe_a) {
                            next = next.min(p);
                        }
                        if let Some(p) = cached_next(&mut cache_c, bytes, i, probe_delims) {
                            next = next.min(p);
                        }
                        i = next;
                    } else {
                        // Jump to the next byte any arm above can act on, per active feature.
                        // Cached probes scan each suffix at most once (see `cached_next`).
                        let mut next = bytes.len();
                        if let Some(p) = cached_next(&mut cache_a, bytes, i, probe_a) {
                            next = next.min(p);
                        }
                        if has_link_tails {
                            if let Some(p) =
                                cached_next(&mut cache_b, bytes, i, probe_brackets_bang)
                            {
                                next = next.min(p);
                            }
                        }
                        if let Some(p) = cached_next(&mut cache_c, bytes, i, probe_delims) {
                            next = next.min(p);
                        }
                        i = next;
                    }
                }
            }
        }
    }

    // Fast exit when nothing actually needs stripping or escaping.
    if !has_code_spans && !has_link_tails && !any_stripped && !has_backslash {
        if has_amp {
            emit(&decode_html_entities(input));
        } else {
            emit(input);
        }
        return;
    }

    // Pass 3: emit stripped inline text in contiguous slices.
    scratch.skip_at.clear();
    if has_amp {
        scratch.prose.clear();
    }

    let mut code_cursor = SpanCursor::new(&scratch.code_spans);
    let probe_a3: fn(&[u8]) -> Option<usize> =
        if has_code_spans { probe_backslash_backtick } else { probe_backslash };
    let mut cache_a3: ProbeCache = None;
    let mut cache_b3: ProbeCache = None;
    let mut cache_c3: ProbeCache = None;
    let mut i = 0usize;
    let mut run_start = 0usize;

    macro_rules! flush_run {
        ($end:expr) => {
            if run_start < $end {
                let slice = &input[run_start..$end];
                if has_amp {
                    scratch.prose.push_str(slice);
                } else {
                    emit(slice);
                }
            }
        };
    }

    macro_rules! flush_prose_entities {
        () => {
            if has_amp && !scratch.prose.is_empty() {
                emit(&decode_html_entities(&scratch.prose));
                scratch.prose.clear();
            }
        };
    }

    while i < bytes.len() {
        let b = bytes[i];
        if !PASS2_SPECIAL[usize::from(b)] {
            i += 1;
            if has_code_spans || has_link_tails {
                // Jump to the next byte an arm below can act on, per active feature:
                // escapes always; backticks with code spans; links with link tails;
                // delimiters only when some were stripped. Cached probes scan each
                // suffix at most once (see `cached_next`).
                let mut next = bytes.len();
                if let Some(p) = cached_next(&mut cache_a3, bytes, i, probe_a3) {
                    next = next.min(p);
                }
                if has_link_tails {
                    if let Some(p) = cached_next(&mut cache_b3, bytes, i, probe_brackets_bang) {
                        next = next.min(p);
                    }
                }
                if any_stripped {
                    if let Some(p) = cached_next(&mut cache_c3, bytes, i, probe_delims) {
                        next = next.min(p);
                    }
                }
                i = next;
            } else if any_stripped {
                // Only backslash escapes and stripped delimiters need processing here.
                let mut next = bytes.len();
                if let Some(p) = cached_next(&mut cache_c3, bytes, i, probe_delims) {
                    next = next.min(p);
                }
                if let Some(p) = cached_next(&mut cache_a3, bytes, i, probe_a3) {
                    next = next.min(p);
                }
                i = next;
            } else {
                i = cached_next(&mut cache_a3, bytes, i, probe_backslash).unwrap_or(bytes.len());
            }
            continue;
        }
        if b == b']' && !scratch.skip_at.is_empty() {
            if let Some(&jump_to) = scratch.skip_at.get(&i) {
                flush_run!(i);
                i = jump_to;
                run_start = i;
                continue;
            }
            i += 1;
            continue;
        }
        if any_stripped && matches!(b, b'*' | b'_' | b'~') && has_strip_bit(&scratch.strip_bits, i)
        {
            flush_run!(i);
            i += 1;
            run_start = i;
            continue;
        }
        match b {
            b'\\' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() => {
                // Emit backslash-escaped punctuation outside HTML entity decoding so `\&copy;`
                // stays literal `&copy;` while unescaped `&copy;` decodes.
                flush_run!(i);
                flush_prose_entities!();
                emit(&input[i + 1..i + 2]);
                i += 2;
                run_start = i;
            }
            b'`' if has_code_spans => {
                if let Some((end, after)) = code_cursor.get(i) {
                    let mut ticks = 1usize;
                    while i + ticks < bytes.len() && bytes[i + ticks] == b'`' {
                        ticks += 1;
                    }
                    flush_run!(i);
                    flush_prose_entities!();
                    emit(input[i + ticks..end].trim());
                    i = after;
                    run_start = i;
                } else {
                    while i < bytes.len() && bytes[i] == b'`' {
                        i += 1;
                    }
                }
            }
            b'!' if has_link_tails && bytes.get(i + 1) == Some(&b'[') => {
                if let Some(&(close, after)) = scratch.link_tails.get(&(i + 1)) {
                    flush_run!(i);
                    scratch.skip_at.insert(close, after);
                    i += 2;
                    run_start = i;
                } else {
                    i += 1;
                }
            }
            b'[' if has_link_tails => {
                if let Some(&(close, after)) = scratch.link_tails.get(&i) {
                    flush_run!(i);
                    scratch.skip_at.insert(close, after);
                    i += 1;
                    run_start = i;
                } else {
                    i += 1;
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    flush_run!(bytes.len());
    flush_prose_entities!();

    // Restore bitset invariant (all zeros) for the next call, shrinking oversized scratch buffers.
    if any_stripped {
        scratch.strip_bits[..strip_words].fill(0);
    }
    if scratch.strip_bits.capacity() > 8192 {
        scratch.strip_bits = Vec::new();
    }
}

/// Writes a GitHub-compatible heading anchor slug into `slug` (reusing its allocation).
fn github_slug_into(heading: &str, slug: &mut String) {
    slug.clear();
    if heading.is_ascii() {
        // `trim_ascii` keeps `\x0b`, which Unicode `trim` (and the slug loop below) treats as
        // whitespace; trim the full ASCII whitespace set so edge VT cannot become a `-`.
        let bytes = heading.as_bytes();
        let mut start = 0usize;
        let mut end = bytes.len();
        while start < end && is_ascii_char_ws(bytes[start]) {
            start += 1;
        }
        while end > start && is_ascii_char_ws(bytes[end - 1]) {
            end -= 1;
        }
        for &b in &bytes[start..end] {
            match b {
                b'A'..=b'Z' => slug.push(char::from(b.to_ascii_lowercase())),
                b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => slug.push(char::from(b)),
                _ if is_ascii_char_ws(b) => slug.push('-'),
                _ => {}
            }
        }
        if slug.is_empty() {
            slug.push_str("section");
        }
        return;
    }
    for ch in heading.trim().chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                slug.push(lower);
            }
        } else if is_combining_mark(ch) || ch == '-' || ch == '_' {
            slug.push(ch);
        } else if ch.is_whitespace() {
            slug.push('-');
        }
    }
    if slug.is_empty() {
        slug.push_str("section");
    }
}

/// Computes a GitHub-compatible heading anchor slug: lowercase, strip punctuation while keeping
/// Unicode letters, numbers, combining marks, hyphens, and underscores, and map each space to `-`.
#[cfg(test)]
fn github_slug(heading: &str) -> String {
    let mut slug = String::with_capacity(heading.len());
    github_slug_into(heading, &mut slug);
    slug
}

/// O(1) amortized unique slug allocator: tracks all assigned slugs alongside the next candidate
/// numeric suffix per base string so thousands of repeated headings allocate in linear time.
#[derive(Default)]
struct SlugAllocator {
    used: FxHashSet<String>,
    next_suffix: FxHashMap<String, usize>,
}

impl SlugAllocator {
    fn allocate(&mut self, base: &str) -> String {
        let owned = base.to_owned();
        if self.used.insert(owned.clone()) {
            return owned;
        }
        let counter = match self.next_suffix.get_mut(base) {
            Some(c) => c,
            None => self.next_suffix.entry(base.to_owned()).or_insert(1),
        };
        loop {
            let candidate = format!("{base}-{}", *counter);
            *counter += 1;
            if !self.used.contains(&candidate) {
                self.used.insert(candidate.clone());
                return candidate;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Finalizing documents per page
// ---------------------------------------------------------------------------

/// Streams finalized `SiteDoc`s one section at a time so pages with long URLs and thousands
/// of headings never retain a `Vec<SiteDoc>` of all section URLs in memory simultaneously.
struct PageEmitter<'a, F> {
    page_url: SharedStr,
    page_title: SharedStr,
    meta_description: &'a str,
    split_sections: bool,
    anchors: SlugAllocator,
    is_root: bool,
    emitted_any: bool,
    on_doc: F,
}

impl<'a, F: FnMut(SiteDoc) -> io::Result<()>> PageEmitter<'a, F> {
    fn new(
        page_url: &str,
        page_title: &str,
        meta_description: &'a str,
        split_sections: bool,
        on_doc: F,
    ) -> Self {
        Self {
            page_url: SharedStr::new(page_url),
            page_title: SharedStr::new(truncate_utf8(page_title, MAX_TITLE_BYTES)),
            meta_description,
            split_sections,
            anchors: SlugAllocator::default(),
            is_root: true,
            emitted_any: false,
            on_doc,
        }
    }

    fn emit_draft(&mut self, draft: SectionDraft, has_following_split: bool) -> io::Result<()> {
        let was_root = self.is_root;
        self.is_root = false;

        // `draft.body` is already whitespace-collapsed incrementally while appending prose, and
        // `meta_description` is collapsed once at extraction time, avoiding redundant full-body
        // copies on every section.
        let body = if was_root && !self.meta_description.is_empty() {
            if draft.body.contains(self.meta_description) {
                draft.body
            } else if draft.body.is_empty() {
                self.meta_description.to_owned()
            } else {
                let mut combined =
                    String::with_capacity(self.meta_description.len() + 1 + draft.body.len());
                combined.push_str(self.meta_description);
                combined.push(' ');
                combined.push_str(&draft.body);
                combined
            }
        } else {
            draft.body
        };

        let code = clean_code(draft.code);
        let section = if draft.section.len() <= MAX_TITLE_BYTES {
            draft.section
        } else {
            truncate_utf8(&draft.section, MAX_TITLE_BYTES).to_owned()
        };

        // Skip an empty root intro when the page starts straight with a split heading.
        if was_root
            && self.split_sections
            && has_following_split
            && body.is_empty()
            && code.is_empty()
        {
            return Ok(());
        }
        // Skip empty trailing/duplicate sections that have no heading and no content.
        if !was_root && body.is_empty() && code.is_empty() && section.is_empty() {
            return Ok(());
        }

        let full_url = match draft.anchor {
            Some(SectionAnchor::RawHtml(anchor)) => {
                let encoded = percent_encode_component(&anchor);
                let unique = self.anchors.allocate(&encoded);
                let mut u = String::with_capacity(self.page_url.len() + 1 + unique.len());
                u.push_str(self.page_url.as_str());
                u.push('#');
                u.push_str(&unique);
                u
            }
            Some(SectionAnchor::PreallocatedSlug(slug)) => {
                let encoded = percent_encode_component(&slug);
                let mut u = String::with_capacity(self.page_url.len() + 1 + encoded.len());
                u.push_str(self.page_url.as_str());
                u.push('#');
                u.push_str(&encoded);
                u
            }
            None => self.page_url.as_str().to_owned(),
        };

        // Keep unique deterministic `id` derived from `full_url`, and enforce `MAX_TEXT_VALUE_BYTES`
        // (4096) on the `url` filter field identically across `--out`, `--ndjson`, and `--json`.
        let id = bounded_doc_id(&full_url);
        let url = if full_url.len() <= MAX_TEXT_VALUE_BYTES {
            full_url
        } else {
            self.page_url.as_str().to_owned()
        };

        self.emitted_any = true;
        (self.on_doc)(SiteDoc {
            id,
            title: self.page_title.clone(),
            section,
            code,
            body,
            url,
            page_url: self.page_url.clone(),
        })
    }

    fn finish(mut self, last_draft: SectionDraft) -> io::Result<()> {
        self.emit_draft(last_draft, false)?;
        if !self.emitted_any && !self.page_title.is_empty() {
            let url = self.page_url.as_str().to_owned();
            (self.on_doc)(SiteDoc {
                id: bounded_doc_id(&url),
                title: self.page_title,
                section: String::new(),
                code: String::new(),
                body: self.meta_description.to_owned(),
                url,
                page_url: self.page_url,
            })?;
        }
        Ok(())
    }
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

/// Returns `true` for any filename owned by TalonSearch's daemon or CLI operations (alias
/// metadata, locks, staging/recovery directories, backup/restore/rebuild work dirs, and CDC
/// checkpoints/markers). Core index files (`manifest.json`, `schema.json`, `state.shm`, `l0.wal*`,
/// `writer.lock`, segments, `private/`) are refused when targeting inside a genuine TalonSearch
/// index directory via [`talonsearch_core::is_index_dir`], avoiding false positives on unrelated
/// PWA `manifest.json` or project `schema.json` files.
fn is_reserved_destination_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        ".lock" | "aliases.json" | "aliases.json.tmp" | "aliases.lock" | "aliases.coord.lock"
    ) {
        return true;
    }
    if lower.starts_with(".aliases")
        || lower.starts_with(".talonsearch")
        || lower.starts_with(".pg-")
        || lower.starts_with(".mysql-")
    {
        return true;
    }
    if lower.starts_with('.') {
        if lower.strip_suffix(".backup.json").is_some() {
            return true;
        }
        if lower.rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                ext,
                "next"
                    | "previous"
                    | "backup"
                    | "restore"
                    | "rebuild"
                    | "lock"
                    | "fill"
                    | "tmp"
                    | "part"
                    | "compare-stale"
                    | "where-filtered"
                    | "checkpoint"
                    | "server"
                    | "slot"
                    | "pos"
            )
        }) {
            return true;
        }
    }
    false
}

/// Refuses creating or publishing into reserved TalonSearch daemon/CLI/index filenames.
fn refuse_reserved_destination(path: &Path) -> io::Result<()> {
    let abs = std::path::absolute(path)?;
    let Some(name) = abs.file_name().and_then(|s| s.to_str()) else {
        return Ok(());
    };
    let index_managed = abs.parent().is_some_and(talonsearch_core::is_index_dir)
        && (talonsearch_core::is_index_file(name)
            || talonsearch_core::is_index_file(&name.to_ascii_lowercase()));
    if is_reserved_destination_name(name) || index_managed {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing reserved TalonSearch path '{}'; choose a different output name",
                path.display()
            ),
        ));
    }
    Ok(())
}

/// Refuses creating or publishing a new index at `out` when an interrupted rebuild or restore left
/// the previous index set aside at `previous_dir(out)/manifest.json`, matching
/// `talonsearch-core`'s `refuse_set_aside`.
fn refuse_set_aside_index(out: &Path) -> io::Result<()> {
    let previous = talonsearch_core::previous_dir(out)?;
    if previous.join("manifest.json").exists() {
        let name = out.file_name().unwrap_or_default().display();
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "a rebuild or restore of '{}' was stopped halfway, or is still running, and the index is in '{}'; to put it back, type `talonsearch search {name} word` where talonsearch.json is, or to begin a new one, delete that directory",
                out.display(),
                previous.display()
            ),
        ));
    }
    Ok(())
}

/// Walks up every ancestor of `path` (including `path` itself):
/// - For missing paths (`NotFound`), refuses reserved daemon/CLI/index names, interrupted-rebuild
///   set-aside directories, and persisted daemon alias collisions before `create_dir_all` runs.
/// - For existing ancestor directories, refuses publishing anywhere inside a reserved TalonSearch
///   operation/staging directory (`.<name>.next`, `.<name>.previous`, `.<name>.backup`,
///   `.<name>.restore`, `.<name>.rebuild`, etc.) OR anywhere inside an existing TalonSearch index
///   directory (which protects segment directories, `private/`, and foreign-file invariants).
fn refuse_missing_ancestor_collisions(path: &Path) -> io::Result<()> {
    let abs = std::path::absolute(path)?;
    let mut cur = abs.as_path();
    let mut seen_existing = false;
    loop {
        if !seen_existing {
            match fs::symlink_metadata(cur) {
                Ok(_) => {
                    seen_existing = true;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    refuse_reserved_destination(cur)?;
                    refuse_set_aside_index(cur)?;
                    talonsearch_core::refuse_alias_collision(cur)?;
                }
                Err(e) => return Err(e),
            }
        }
        if seen_existing {
            if cur.file_name().and_then(|s| s.to_str()).is_some_and(is_reserved_destination_name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing destination '{}' inside reserved TalonSearch directory '{}'",
                        path.display(),
                        cur.display()
                    ),
                ));
            }
            if talonsearch_core::is_index_dir(cur) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing destination '{}' inside existing TalonSearch index directory '{}'",
                        path.display(),
                        cur.display()
                    ),
                ));
            }
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent == cur || parent.as_os_str().is_empty() {
            break;
        }
        cur = parent;
    }
    Ok(())
}

/// Acquires the short-lived alias coordination lock in `parent` when daemon alias metadata
/// (`aliases.lock` or `aliases.json`) is present, matching `Config::swap_in` and `claim_new`.
fn maybe_lock_alias_coord(parent: &Path) -> io::Result<Option<File>> {
    if parent.join("aliases.lock").exists() || parent.join("aliases.json").exists() {
        Ok(Some(talonsearch_core::lock_alias_coord(parent)?))
    } else {
        Ok(None)
    }
}

/// Validates normalized `--out` and `--ndjson` destinations before anything is created or written.
/// Both targets must be new (non-existent), free of symlink path components, persisted alias
/// collisions, and interrupted-rebuild set-aside directories (on both the leaf and any missing
/// ancestor), and non-overlapping.
fn validate_output_destinations(out_dir: Option<&Path>, ndjson: Option<&Path>) -> io::Result<()> {
    if let Some(out) = out_dir {
        refuse_symlink_components(out, out)?;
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
        refuse_missing_ancestor_collisions(out)?;
    }

    if let Some(path) = ndjson.filter(|p| *p != Path::new("-")) {
        refuse_symlink_components(path, path)?;
        match fs::symlink_metadata(path) {
            Ok(_) => {
                return Err(fail(format!("{} already exists", path.display())));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        refuse_missing_ancestor_collisions(path)?;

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

/// Appends a JSON-escaped string value matching `serde_json` / `talonsearch-core`'s `write_text`.
fn push_json_str(out: &mut Vec<u8>, text: &str) {
    out.push(b'"');
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        // SWAR-scan for the next byte needing escape (`< 0x20`, `"`, or `\`), jumping 8 bytes
        // at a time; candidates are verified scalar because SWAR zero masks can overshoot by
        // one byte after a true hit.
        let mut pos = i;
        let found = loop {
            let rem = &bytes[pos..];
            if rem.len() < 8 {
                let mut j = pos;
                while j < bytes.len() && !(bytes[j] < 0x20 || bytes[j] == b'"' || bytes[j] == b'\\')
                {
                    j += 1;
                }
                break j;
            }
            let w = u64::from_le_bytes(rem[..8].try_into().unwrap());
            let x = w & 0xE0E0_E0E0_E0E0_E0E0;
            let m = swar_has_zero_mask(x)
                | swar_has_zero_mask(w ^ 0x2222_2222_2222_2222)
                | swar_has_zero_mask(w ^ 0x5C5C_5C5C_5C5C_5C5C);
            if m == 0 {
                pos += 8;
                continue;
            }
            let idx = pos + (m.trailing_zeros() as usize / 8);
            if bytes[idx] < 0x20 || bytes[idx] == b'"' || bytes[idx] == b'\\' {
                break idx;
            }
            pos = idx + 1;
        };
        i = found;
        if i >= bytes.len() {
            break;
        }
        let b = bytes[i];
        if start < i {
            out.extend_from_slice(&bytes[start..i]);
        }
        match b {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0c => out.extend_from_slice(b"\\f"),
            _ => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.extend_from_slice(&[
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX[usize::from(b >> 4)],
                    HEX[usize::from(b & 0x0f)],
                ]);
            }
        }
        start = i + 1;
        i = start;
    }
    if start < bytes.len() {
        out.extend_from_slice(&bytes[start..]);
    }
    out.push(b'"');
}

/// Converts a [`SiteDoc`] directly into a [`DocInput`] matching `site_schema`'s [`DocMapper`]
/// layout bit-for-bit without allocating an intermediate `serde_json::Map` or cloning `body`/`code`.
fn site_doc_to_input(mapper: &DocMapper, doc: SiteDoc) -> io::Result<DocInput> {
    if doc.url.len() > MAX_TEXT_VALUE_BYTES {
        return Err(fail(format!(
            "document {}: `url` exceeds {MAX_TEXT_VALUE_BYTES} bytes",
            doc.id
        )));
    }
    if doc.page_url.len() > MAX_TEXT_VALUE_BYTES {
        return Err(fail(format!(
            "document {}: `page_url` exceeds {MAX_TEXT_VALUE_BYTES} bytes",
            doc.id
        )));
    }

    let id_val = Value::String(doc.id);
    let (id, key) = mapper
        .parse_id(&id_val)
        .map_err(|e| fail(format!("document {}: {e}", id_val.as_str().unwrap_or(""))))?;

    // Build `extra` in exact alphabetical field-name order matching `DocMapper::read_doc`:
    // `body` (when empty), `code` (when empty), `page_url`, `section`, `title`, `url`.
    let est = 64 + doc.page_url.len() + doc.section.len() + doc.title.len() + doc.url.len();
    let mut extra_bytes = Vec::with_capacity(est);
    if doc.body.is_empty() {
        extra_bytes.extend_from_slice(br#","body":"""#);
    }
    if doc.code.is_empty() {
        extra_bytes.extend_from_slice(br#","code":"""#);
    }
    extra_bytes.extend_from_slice(br#","page_url":"#);
    push_json_str(&mut extra_bytes, doc.page_url.as_str());
    extra_bytes.extend_from_slice(br#","section":"#);
    push_json_str(&mut extra_bytes, &doc.section);
    extra_bytes.extend_from_slice(br#","title":"#);
    push_json_str(&mut extra_bytes, doc.title.as_str());
    extra_bytes.extend_from_slice(br#","url":"#);
    push_json_str(&mut extra_bytes, &doc.url);
    extra_bytes[0] = b'{';
    extra_bytes.push(b'}');
    let extra = String::from_utf8(extra_bytes).map_err(io::Error::other)?;

    // `site_schema` places both `title` and `section` in `Group::Title`, joined by `\n` when both
    // are non-empty.
    let title = match (doc.title.is_empty(), doc.section.is_empty()) {
        (true, true) => String::new(),
        (false, true) => doc.title.as_str().to_owned(),
        (true, false) => doc.section,
        (false, false) => {
            let mut combined = String::with_capacity(doc.title.len() + 1 + doc.section.len());
            combined.push_str(doc.title.as_str());
            combined.push('\n');
            combined.push_str(&doc.section);
            combined
        }
    };

    Ok(DocInput { id, code: doc.code, title, body: doc.body, key, extra, ..DocInput::default() })
}

/// Streaming index writer that builds inside a private (mode `0700`) sibling staging directory
/// and publishes into the absent `--out` path only after compaction succeeds, never exposing a
/// half-built index at `--out` or removing any pre-existing directory.
struct FreshIndex {
    out: PathBuf,
    parent: PathBuf,
    staging: PathBuf,
    published: bool,
    engine: Option<TalonEngine>,
    pending: Vec<SiteDoc>,
    batch_bytes: usize,
}

impl FreshIndex {
    fn create(out: &Path, language: StemmerMode) -> io::Result<Self> {
        let out = normalize_output_path(out)?;
        match fs::symlink_metadata(&out) {
            Ok(_) => {
                return Err(fail(format!(
                    "{} already exists; choose a new directory or remove it first",
                    out.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        refuse_missing_ancestor_collisions(&out)?;

        let parent =
            out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")).to_owned();
        fs::create_dir_all(&parent)?;
        let name = out.file_name().unwrap_or_default().to_string_lossy();
        let pid = std::process::id();
        let mut n = 0usize;
        let staging = loop {
            let candidate = parent.join(format!(".{name}.index-site-{pid}-{n}.tmp"));
            match create_private_dir(&candidate) {
                Ok(()) => break candidate,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
                Err(e) => return Err(e),
            }
        };

        let schema = site_schema(language);
        let engine = match TalonEngine::create_empty(&staging, schema) {
            Ok(eng) => eng,
            Err(e) => {
                let _ = fs::remove_dir_all(&staging);
                return Err(e);
            }
        };

        Ok(Self {
            out,
            parent,
            staging,
            published: false,
            engine: Some(engine),
            pending: Vec::new(),
            batch_bytes: 0,
        })
    }

    fn push_doc(&mut self, doc: SiteDoc) -> io::Result<()> {
        self.batch_bytes += doc.text_bytes();
        self.pending.push(doc);
        if self.pending.len() >= INDEX_BATCH_DOCS || self.batch_bytes >= INDEX_BATCH_BYTES {
            self.flush_batch()?;
        }
        Ok(())
    }

    fn flush_batch(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let eng = self.engine.as_ref().expect("engine open until commit/abort");
        let mapper = eng.mapper();
        let pending = std::mem::take(&mut self.pending);
        self.batch_bytes = 0;
        let batch: Vec<DocInput> = if pending.len() >= 256 {
            pending
                .into_par_iter()
                .map(|doc| site_doc_to_input(mapper, doc))
                .collect::<io::Result<_>>()?
        } else {
            pending
                .into_iter()
                .map(|doc| site_doc_to_input(mapper, doc))
                .collect::<io::Result<_>>()?
        };
        let _ = eng.upsert(batch)?;
        Ok(())
    }

    fn finish_compaction(&mut self) -> io::Result<()> {
        if self.engine.is_none() {
            return Ok(());
        }
        self.flush_batch()?;
        let eng = self.engine.take().expect("engine open until compaction");
        eng.compact(talonsearch_core::default_threads())?;
        drop(eng);
        Ok(())
    }

    fn publish(mut self) -> io::Result<()> {
        self.finish_compaction()?;

        // Serialize final publication against concurrent daemon alias updates, and refuse to
        // clobber a competing destination, collide with a persisted alias, or hide an
        // interrupted-rebuild set-aside index created while we were building.
        let _alias_coord = maybe_lock_alias_coord(&self.parent)?;
        match fs::symlink_metadata(&self.out) {
            Ok(_) => {
                return Err(fail(format!(
                    "{} already exists; choose a new directory or remove it first",
                    self.out.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        refuse_missing_ancestor_collisions(&self.out)?;

        fs::rename(&self.staging, &self.out).map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty => fail(format!(
                "{} already exists; choose a new directory or remove it first",
                self.out.display()
            )),
            _ => e,
        })?;
        self.published = true;
        talonsearch_core::sync_dir(&self.parent)?;
        Ok(())
    }

    #[cfg(test)]
    fn commit(self) -> io::Result<()> {
        self.publish()
    }

    fn abort(mut self) {
        drop(self.engine.take());
        if !self.published {
            let _ = fs::remove_dir_all(&self.staging);
            self.published = true;
        }
    }
}

impl Drop for FreshIndex {
    fn drop(&mut self) {
        drop(self.engine.take());
        if !self.published {
            let _ = fs::remove_dir_all(&self.staging);
        }
    }
}

/// Serializes a [`SiteDoc`] into a single compact NDJSON line ending with `\n`, matching
/// `serde_json::to_writer` byte-for-byte without per-field serde visitor overhead.
fn write_site_doc_ndjson_line(buf: &mut Vec<u8>, doc: &SiteDoc) {
    buf.clear();
    buf.reserve(doc.text_bytes() + 96);
    buf.extend_from_slice(br#"{"id":"#);
    push_json_str(buf, &doc.id);
    buf.extend_from_slice(br#","title":"#);
    push_json_str(buf, doc.title.as_str());
    buf.extend_from_slice(br#","section":"#);
    push_json_str(buf, &doc.section);
    buf.extend_from_slice(br#","code":"#);
    push_json_str(buf, &doc.code);
    buf.extend_from_slice(br#","body":"#);
    push_json_str(buf, &doc.body);
    buf.extend_from_slice(br#","url":"#);
    push_json_str(buf, &doc.url);
    buf.extend_from_slice(br#","page_url":"#);
    push_json_str(buf, doc.page_url.as_str());
    buf.extend_from_slice(b"}\n");
}

/// Streaming NDJSON writer that claims absent file targets exclusively at publication via
/// `create_new(true)`, matching `talonsearch export` without overwriting existing files.
enum StagedNdjson {
    Stdout {
        writer: io::BufWriter<Box<dyn Write>>,
        line_buf: Vec<u8>,
    },
    File {
        target: PathBuf,
        parent: PathBuf,
        part: PathBuf,
        writer: Option<io::BufWriter<File>>,
        line_buf: Vec<u8>,
    },
}

impl StagedNdjson {
    const BUF_BYTES: usize = 256 * 1024;

    #[cfg(test)]
    fn prepare(target: &Path) -> io::Result<Self> {
        Self::prepare_with_stdout(target, Box::new(io::stdout()))
    }

    fn prepare_with_stdout(target: &Path, stdout: Box<dyn Write>) -> io::Result<Self> {
        if target == Path::new("-") {
            return Ok(Self::Stdout {
                writer: io::BufWriter::with_capacity(Self::BUF_BYTES, stdout),
                line_buf: Vec::with_capacity(2048),
            });
        }
        let target = normalize_output_path(target)?;
        match fs::symlink_metadata(&target) {
            Ok(_) => return Err(fail(format!("{} already exists", target.display()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        refuse_missing_ancestor_collisions(&target)?;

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

        Ok(Self::File {
            target,
            parent,
            part,
            writer: Some(io::BufWriter::with_capacity(Self::BUF_BYTES, file)),
            line_buf: Vec::with_capacity(2048),
        })
    }

    fn write_doc(&mut self, doc: &SiteDoc) -> io::Result<()> {
        match self {
            Self::Stdout { writer, line_buf } => {
                write_site_doc_ndjson_line(line_buf, doc);
                writer.write_all(line_buf)
            }
            Self::File { writer, line_buf, .. } => {
                let w = writer.as_mut().expect("ndjson file open until flush_and_sync");
                write_site_doc_ndjson_line(line_buf, doc);
                w.write_all(line_buf)
            }
        }
    }

    fn flush_and_sync(&mut self) -> io::Result<()> {
        match self {
            Self::Stdout { writer, .. } => writer.flush(),
            Self::File { writer, .. } => {
                if let Some(mut w) = writer.take() {
                    w.flush()?;
                    w.into_inner().map_err(io::IntoInnerError::into_error)?.sync_all()?;
                }
                Ok(())
            }
        }
    }

    fn commit_flushed(mut self) -> io::Result<Option<PathBuf>> {
        if let Err(e) = self.flush_and_sync() {
            self.abort();
            return Err(e);
        }
        match self {
            Self::Stdout { .. } => Ok(None),
            Self::File { target, parent, part, .. } => {
                let _alias_coord = match maybe_lock_alias_coord(&parent) {
                    Ok(lock) => lock,
                    Err(e) => {
                        let _ = fs::remove_file(&part);
                        return Err(e);
                    }
                };
                if let Err(e) = refuse_missing_ancestor_collisions(&target) {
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
                talonsearch_core::sync_dir(&parent)?;
                Ok(Some(target))
            }
        }
    }

    #[cfg(test)]
    fn commit(self) -> io::Result<()> {
        let _ = self.commit_flushed()?;
        Ok(())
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
    use serde_json::Map;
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
            decode_html_entities("A &amp; B &lt;tag&gt; &quot;hi&quot; &#39;ok&#39; a&nbsp;b"),
            "A & B <tag> \"hi\" 'ok' a b"
        );
        assert_eq!(decode_html_entities("it&#8217;s &#x2014; &#X2605;"), "it\u{2019}s \u{2014} ★");
        assert_eq!(decode_html_entities("AT&T &unknown; &"), "AT&T &unknown; &");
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
        // Vertical tabs at the edges trim like other whitespace; interior VT becomes `-`.
        assert_eq!(github_slug("\x0bHello\x0bWorld\x0b"), "hello-world");
        // An empty collapse chunk is a no-op and must not consume a pending separator.
        let mut out = String::from("a");
        let mut pending_ws = true;
        append_collapsed_ws(&mut out, &mut pending_ws, "");
        assert_eq!(out, "a");
        assert!(pending_ws);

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
    fn inline_stripping_is_linear_on_link_plus_emphasis_without_backslash() {
        // A valid link activates the link-aware jumps in passes 2 and 3; with no
        // backslash anywhere, an uncached backslash probe rescans the suffix per gap.
        let mut input = String::from("[guide](/target) ");
        for _ in 0..300_000 {
            input.push_str("*a* ");
        }
        let started = Instant::now();
        let out = strip_inline_markdown(&input);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "link-plus-emphasis took {:?} on {} bytes",
            started.elapsed(),
            input.len()
        );
        assert!(out.starts_with("guide a a a"), "unexpected output start: {out:.40}");
        assert_eq!(out.matches('a').count(), 300_000);
    }

    #[test]
    fn inline_stripping_is_linear_on_unmatched_brackets_with_code_spans() {
        // Unmatched `[` keeps the bracket stack open; code spans in every repetition
        // keep pass 1 probing for a `]` that never comes.
        let mut input = String::with_capacity(200_000 * 9);
        for _ in 0..200_000 {
            input.push_str("a[x `y` ");
        }
        let started = Instant::now();
        let out = strip_inline_markdown(&input);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "unmatched-brackets-with-code took {:?} on {} bytes",
            started.elapsed(),
            input.len()
        );
        assert_eq!(out.matches('x').count(), 200_000);
    }

    #[test]
    fn inline_stripping_is_linear_on_repeated_code_spans_and_emphasis() {
        // Many short code spans (lookup-heavy) and many emphasized words (delimiter
        // matching plus the emission backslash probe) stay linear.
        let code_spans = "`x` ".repeat(100_000);
        let started = Instant::now();
        let out = strip_inline_markdown(&code_spans);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "repeated code spans took {:?} on {} bytes",
            started.elapsed(),
            code_spans.len()
        );
        assert_eq!(out.matches('x').count(), 100_000);

        let emphasis = "*word* ".repeat(300_000);
        let started = Instant::now();
        let out = strip_inline_markdown(&emphasis);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "repeated emphasis took {:?} on {} bytes",
            started.elapsed(),
            emphasis.len()
        );
        assert_eq!(out.matches("word").count(), 300_000);

        // Repeated defined reference links resolve through the same linear path.
        let mut md = String::from("# Refs\n\n");
        for _ in 0..50_000 {
            md.push_str("[x][r] ");
        }
        md.push_str("\n\n[r]: /url\n");
        let started = Instant::now();
        let docs = extract_markdown(&md, "/refs", "refs", true);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "repeated reference links took {:?}",
            started.elapsed()
        );
        assert_eq!(docs.iter().map(|d| d.body.matches('x').count()).sum::<usize>(), 50_000);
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

        // Symlinked `<site-dir>` root is refused with no suffix, `/`, `/.`, `/./`, nested `link/sub`,
        // and relative `link/sub`.
        fs::create_dir_all(site.join("public")).unwrap();
        fs::write(site.join("public/index.html"), "<title>Nested</title><p>Sub</p>").unwrap();
        let nested_abs = link_site.join("public");
        let mut candidates = vec![
            link_site.clone(),
            PathBuf::from(format!("{}/", link_site.display())),
            PathBuf::from(format!("{}/.", link_site.display())),
            PathBuf::from(format!("{}/./", link_site.display())),
            nested_abs.clone(),
        ];
        if let Ok(cwd) = std::env::current_dir() {
            // Build a thread-safe relative path from `cwd` to `link_site/public` without mutating cwd.
            let cwd_comps: Vec<_> = cwd.components().collect();
            let target_comps: Vec<_> = nested_abs.components().collect();
            let common =
                cwd_comps.iter().zip(target_comps.iter()).take_while(|(a, b)| a == b).count();
            if common > 0 {
                let mut rel = PathBuf::new();
                for _ in common..cwd_comps.len() {
                    rel.push("..");
                }
                for comp in &target_comps[common..] {
                    rel.push(comp.as_os_str());
                }
                candidates.push(rel);
            }
        }
        for candidate in candidates {
            let err = collect_site_docs(&candidate, None, &[], true, MAX_FILE_BYTES).unwrap_err();
            assert!(err.to_string().contains("symbolic link"), "{}: {err}", candidate.display());
        }

        // Symlinked `--out` (including `out-link/.`, `out-link/./`, and nested `out-link/new-idx`)
        // is refused without writing.
        for out_candidate in [
            link_out.clone(),
            PathBuf::from(format!("{}/.", link_out.display())),
            PathBuf::from(format!("{}/./", link_out.display())),
            link_out.join("new-idx"),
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
        assert_eq!(extracted.pages, 2);
        assert_eq!(extracted.docs.len(), 2);
        assert!(extracted.docs.iter().any(|d| d.title == "Root"));
        assert!(extracted.docs.iter().any(|d| d.title == "Nested"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unquoted_trailing_slash_attributes_do_not_self_close_html_elements() {
        let html = r"<main>
            <div data-talonsearch-ignore data-url=/docs/>draft text</div>
            <p>visible</p>
        </main>";
        let docs = extract_html(html, "/page.html", "page", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].body, "visible");
        assert!(!docs[0].body.contains("draft text"));

        let html_id = r"<main><h2 id=api/>Heading</h2><p>Details</p></main>";
        let docs = extract_html(html_id, "/page.html", "page", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].url, "/page.html#api%2F");
        assert_eq!(docs[0].section, "Heading");
        assert_eq!(docs[0].body, "Details");

        // Foreign `<svg ... />` with standalone `/` outside attribute values still self-closes.
        let svg_html = r#"<main><svg viewBox="0 0 10 10" /><p>after svg</p></main>"#;
        let docs = extract_html(svg_html, "/svg.html", "svg", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].body, "after svg");
    }

    #[test]
    fn rcdata_textarea_and_title_do_not_tokenize_inner_angle_brackets() {
        let html = r#"<!doctype html>
<html>
<head>
  <div data-talonsearch-ignore>
    <title></div></title>
    <meta name="description" content="leaked secret meta">
  </div>
  <title>a < b &amp; c</title>
</head>
<body>
  <main>
    <div data-talonsearch-ignore><textarea></div></textarea><p>draft note</p></div>
    <p>visible</p>
  </main>
</body>
</html>"#;

        let docs = extract_html(html, "/rcdata.html", "fallback", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].title, "a < b & c");
        assert_eq!(docs[0].body, "visible");
        assert!(!docs[0].body.contains("draft note"));
        assert!(!docs[0].body.contains("leaked secret meta"));
    }

    #[test]
    fn site_relative_dot_slash_excludes_normalize_prefix_and_globs() {
        let site = temp_dir("dot_slash_excludes");
        fs::create_dir_all(site.join("drafts/sub")).unwrap();
        fs::create_dir_all(site.join("drafts-guide")).unwrap();

        fs::write(site.join("index.html"), "<title>Home</title><p>Hello</p>").unwrap();
        fs::write(site.join("drafts/a.md"), "# Draft A").unwrap();
        fs::write(site.join("drafts/sub/b.md"), "# Draft B").unwrap();
        fs::write(site.join("drafts/keep.html"), "<title>Draft HTML</title><p>Keep</p>").unwrap();
        fs::write(site.join("drafts-guide/index.html"), "<title>Drafts Guide</title><p>Keep</p>")
            .unwrap();

        // Prefix rule `./drafts` skips `/drafts/...` while keeping `/drafts-guide/index.html`.
        let extracted =
            collect_site_docs(&site, None, &["./drafts".to_owned()], true, MAX_FILE_BYTES).unwrap();
        let urls: Vec<&str> = extracted.docs.iter().map(|d| d.url.as_str()).collect();
        assert_eq!(urls, vec!["/drafts-guide/", "/"]);

        // Glob rule `./drafts/**/*.md` skips nested Markdown under `/drafts` while keeping HTML
        // and `/drafts-guide/index.html`.
        let extracted2 =
            collect_site_docs(&site, None, &["./drafts/**/*.md".to_owned()], true, MAX_FILE_BYTES)
                .unwrap();
        let urls2: Vec<&str> = extracted2.docs.iter().map(|d| d.url.as_str()).collect();
        assert_eq!(urls2, vec!["/drafts/keep.html", "/drafts-guide/", "/"]);

        let _ = fs::remove_dir_all(&site);
    }

    #[test]
    fn streams_thousands_of_sections_with_long_page_url_without_buffering_vec() {
        use std::fmt::Write as _;

        let long_url = format!("/{}", "segment/".repeat(300));
        assert!(long_url.len() > 2_000);

        // HTML streaming: 3,000 headings, verify `PageEmitter` emits one `SiteDoc` at a time
        // without retaining prior sections (`Arc::strong_count == 2`: emitter + current doc).
        let mut html = String::from("<html><head><title>Large Page</title></head><body><main>");
        for i in 0..3_000 {
            let _ = write!(html, "<h2 id=\"s{i}\">Section {i}</h2><p>Body {i}</p>");
        }
        html.push_str("</main></body></html>");

        let mut html_count = 0usize;
        stream_html_docs(&html, &long_url, "large", true, &mut |doc| {
            assert_eq!(Arc::strong_count(&doc.page_url.0), 2);
            assert_eq!(Arc::strong_count(&doc.title.0), 2);
            assert!(doc.url.starts_with(&long_url));
            assert!(doc.id.len() <= MAX_KEY_BYTES);
            html_count += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(html_count, 3_000);

        // Markdown streaming: 3,000 headings, same O(1) live `SiteDoc` invariant.
        let mut md = String::from("# Large Markdown\n\n");
        for i in 0..3_000 {
            let _ = write!(md, "## Section {i}\n\nBody {i}\n\n");
        }
        let mut md_count = 0usize;
        stream_markdown_docs(&md, &long_url, "large", true, &mut |doc| {
            assert_eq!(Arc::strong_count(&doc.page_url.0), 2);
            assert_eq!(Arc::strong_count(&doc.title.0), 2);
            assert!(doc.url.starts_with(&long_url));
            assert!(doc.id.len() <= MAX_KEY_BYTES);
            md_count += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(md_count, 3_000);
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

    #[test]
    fn fresh_index_stages_in_private_dir_and_refuses_competing_target() {
        let root = temp_dir("fresh_staging");
        let out = root.join("published-idx");

        // Staging build keeps `out` absent and uses mode 0700 on Unix.
        let staged = FreshIndex::create(&out, StemmerMode::English).unwrap();
        assert!(!out.exists(), "out must not exist before commit");
        let staging_path = staged.staging.clone();
        assert!(staging_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&staging_path).unwrap().permissions().mode() & 0o777, 0o700);
        }
        staged.abort();
        assert!(!staging_path.exists());
        assert!(!out.exists());

        // Competing destination created mid-build is preserved and staging is cleaned up.
        let staged2 = FreshIndex::create(&out, StemmerMode::English).unwrap();
        let staging_path2 = staged2.staging.clone();
        fs::create_dir(&out).unwrap();
        fs::write(out.join("keep.txt"), "do-not-clobber").unwrap();
        let err = staged2.commit().unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(fs::read_to_string(out.join("keep.txt")).unwrap(), "do-not-clobber");
        assert!(!staging_path2.exists());

        // Clean build publishes with mode 0700 and no staging leftovers.
        let out2 = root.join("clean-idx");
        let staged3 = FreshIndex::create(&out2, StemmerMode::English).unwrap();
        let staging_path3 = staged3.staging.clone();
        staged3.commit().unwrap();
        assert!(out2.join("manifest.json").exists());
        assert!(!staging_path3.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&out2).unwrap().permissions().mode() & 0o777, 0o700);
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn html_implied_end_tags_close_ignored_elements_cleanly() {
        let html = r"<main><ul><li data-pagefind-ignore>draft<li>published</ul><p>installation instructions</p></main>";
        let docs = extract_html(html, "/list.html", "list", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].body, "published installation instructions");
        assert!(!docs[0].body.contains("draft"));

        // Nested list inside an ignored `<li>` stays skipped until the outer sibling `<li>`.
        let nested = r"<main><ul><li data-pagefind-ignore>outer<ul><li>nested</li></ul>tail<li>visible</ul></main>";
        let docs2 = extract_html(nested, "/nested.html", "nested", true);
        assert_eq!(docs2.len(), 1);
        assert_eq!(docs2[0].body, "visible");

        // Implied closes on `<p>`, `<dt>`, and `<td>`.
        let others = r"<main><p data-talonsearch-ignore>ignored para<div>kept div</div><dl><dt data-pagefind-ignore>secret term<dd>kept def</dl><table><tr><td data-talonsearch-ignore>hidden cell<td>kept cell</table></main>";
        let docs3 = extract_html(others, "/others.html", "others", true);
        assert_eq!(docs3.len(), 1);
        assert_eq!(docs3[0].body, "kept div kept def kept cell");
    }

    #[test]
    fn markdown_heading_slugs_reserve_all_levels_and_prevent_suffix_collisions() {
        let md = r"# Setup

## Setup
Second setup heading.

## Disk & memory profile
Profile details.

## Foo
First foo.

## Foo-1
Explicit foo-1.

## Foo
Second foo must become foo-2, not foo-1-1.

#### Notes
Deep notes heading.

## Notes
Later H2 notes must become notes-1.
";
        let docs = extract_markdown(md, "/doc", "doc", true);
        let urls: Vec<&str> = docs.iter().map(|d| d.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "/doc#setup-1",
                "/doc#disk--memory-profile",
                "/doc#foo",
                "/doc#foo-1",
                "/doc#foo-2",
                "/doc#notes-1",
            ]
        );
    }

    #[test]
    fn enforces_max_text_value_bytes_4096_across_out_ndjson_and_json() {
        let root = temp_dir("url_limit");
        let make_site = |label: &str, url_len: usize| -> (PathBuf, String) {
            let site = root.join(label);
            fs::create_dir_all(&site).unwrap();
            // `index.html` maps to `/`, so `base_url` + `/` has length `url_len`.
            let base = format!("/{}", "a".repeat(url_len - 2));
            assert_eq!(base.len() + 1, url_len);
            fs::write(
                site.join("index.html"),
                "<title>Boundary Page</title><main><p>Intro</p><h2 id=\"sec\">Section</h2><p>Body</p></main>",
            )
            .unwrap();
            (site, base)
        };

        // 4095 and 4096 byte encoded `page_url` succeed across `--out`, `--ndjson`, and `--json`,
        // capping section `url` to `page_url` when `#sec` would exceed 4096 while keeping unique IDs.
        for (label, len) in [("len4095", 4095usize), ("len4096", 4096usize)] {
            let (site, base) = make_site(label, len);
            let out = root.join(format!("{label}-idx"));
            let ndjson = root.join(format!("{label}.ndjson"));
            let opts = SiteOptions {
                site_dir: site.clone(),
                out_dir: Some(out.clone()),
                base_url: Some(base.clone()),
                exclude: vec![],
                language: StemmerMode::English,
                sections: true,
                ndjson: Some(ndjson.display().to_string()),
                json: false,
            };
            let summary = run(&opts).unwrap().unwrap();
            assert_eq!(summary.documents, 2);

            let eng = TalonEngine::open(&out).unwrap();
            assert_eq!(eng.sizes().documents, 2);
            let ndjson_text = fs::read_to_string(&ndjson).unwrap();
            let lines: Vec<Value> =
                ndjson_text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
            assert_eq!(lines.len(), 2);
            for line in &lines {
                let u = line["url"].as_str().unwrap();
                let pu = line["page_url"].as_str().unwrap();
                assert!(u.len() <= MAX_TEXT_VALUE_BYTES);
                assert_eq!(pu.len(), len);
                // Every emitted doc ingests cleanly into the site schema.
                eng.mapper().read_doc(line.as_object().unwrap()).unwrap();
            }
            assert_ne!(lines[0]["id"], lines[1]["id"]);
            drop(eng);

            // `--json` path also succeeds via `stream_site_docs`.
            let extracted =
                collect_site_docs(&site, Some(&base), &[], true, MAX_FILE_BYTES).unwrap();
            assert_eq!(extracted.docs.len(), 2);
            assert!(extracted.docs.iter().all(|d| d.url.len() <= MAX_TEXT_VALUE_BYTES));
        }

        // 4097-byte encoded `page_url` fails consistently across `--out`, `--ndjson`, and `--json`
        // without creating partial outputs.
        let (site_over, base_over) = make_site("len4097", 4097);
        let out_over = root.join("over-idx");
        let ndjson_over = root.join("over.ndjson");
        assert!(run(&SiteOptions {
            site_dir: site_over.clone(),
            out_dir: Some(out_over.clone()),
            base_url: Some(base_over.clone()),
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: None,
            json: false,
        })
        .is_err());
        assert!(!out_over.exists());

        assert!(run(&SiteOptions {
            site_dir: site_over.clone(),
            out_dir: None,
            base_url: Some(base_over.clone()),
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: Some(ndjson_over.display().to_string()),
            json: false,
        })
        .is_err());
        assert!(!ndjson_over.exists());

        assert!(run(&SiteOptions {
            site_dir: site_over,
            out_dir: None,
            base_url: Some(base_over),
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: None,
            json: true,
        })
        .is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn backtick_runs_of_distinct_lengths_are_linear_in_comments_and_inline_md() {
        let mut line = String::new();
        for len in 1..=800 {
            for _ in 0..len {
                line.push('`');
            }
            line.push('x');
        }
        let with_comment = format!("{line}<!-- hidden comment -->tail");

        let started = Instant::now();
        let mut in_comment = false;
        let stripped = strip_md_html_comments(&with_comment, &mut in_comment);
        assert!(!in_comment);
        assert!(stripped.ends_with("xtail"));
        assert!(!stripped.contains("hidden comment"));

        let inline = strip_inline_markdown(&stripped);
        assert!(inline.ends_with("xtail"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "distinct backtick runs took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn markdown_frontmatter_parses_yaml_block_scalars_for_title_and_description() {
        let md = r"---
title: >-
  Getting Started
  with TalonSearch
description: |
  Fast embedded search.
  Zero dependencies.
tags:
  - docs
---

Body paragraph stays intact.
";
        let docs = extract_markdown(md, "/start", "start", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].title, "Getting Started with TalonSearch");
        assert!(docs[0].body.contains("Fast embedded search. Zero dependencies."));
        assert!(docs[0].body.contains("Body paragraph stays intact."));
        assert!(!docs[0].title.contains(">-"));
        assert!(!docs[0].body.contains('|'));
    }

    #[test]
    fn markdown_handles_embedded_html_while_preserving_code_and_non_html_angles() {
        let md = r#"<div data-pagefind-ignore>
# Draft Title That Must Be Skipped
</div>

# Guide

Read the <a href="https://example.com/secret-path">install guide</a> for `Vec<String>` and <site-dir>.

Before <div data-pagefind-ignore>single-line draft</div> after.

<div data-pagefind-ignore>
## Ignored Section
Multi-line hidden note.
```rust
fn hidden_code() {}
```
</div>

Use `<div data-pagefind-ignore>literal span</div>` in prose.

```html
<div data-pagefind-ignore>kept fenced html</div>
<a href="https://example.com/in-fence">fenced link</a>
```
"#;
        let docs = extract_markdown(md, "/guide", "guide", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].title, "Guide");
        assert!(docs[0].body.contains("Read the install guide for Vec<String> and <site-dir>."));
        assert!(docs[0].body.contains("Before after."));
        assert!(docs[0]
            .body
            .contains("Use <div data-pagefind-ignore>literal span</div> in prose."));
        assert!(!docs[0].body.contains("secret-path"));
        assert!(!docs[0].body.contains("href="));
        assert!(!docs[0].body.contains("Draft Title"));
        assert!(!docs[0].body.contains("single-line draft"));
        assert!(!docs[0].body.contains("Ignored Section"));
        assert!(!docs[0].body.contains("Multi-line hidden note"));
        assert!(!docs[0].code.contains("hidden_code"));
        assert!(docs[0].code.contains("<div data-pagefind-ignore>kept fenced html</div>"));
        assert!(docs[0].code.contains("https://example.com/in-fence"));
    }

    #[test]
    fn repeated_heading_slugs_are_linear_and_skipped_with_no_sections() {
        use std::fmt::Write as _;

        let mut md = String::from("# Guide\n\n");
        for i in 0..4_000 {
            let _ = writeln!(md, "## Example\nParagraph {i}.\n");
        }

        let started = Instant::now();
        let docs = extract_markdown(&md, "/guide", "guide", true);
        assert_eq!(docs.len(), 4_000);
        assert_eq!(docs[0].url, "/guide#example");
        assert_eq!(docs[1].url, "/guide#example-1");
        assert_eq!(docs[3_999].url, "/guide#example-3999");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "4,000 repeated headings took {:?}",
            started.elapsed()
        );

        let no_sec = extract_markdown(&md, "/guide", "guide", false);
        assert_eq!(no_sec.len(), 1);
        assert_eq!(no_sec[0].url, "/guide");
    }

    #[test]
    fn nested_unclosed_list_items_restore_skip_depth_on_nested_container_close() {
        let html = r"<main><ul><li data-pagefind-ignore>draft<ul><li>inner</ul><li>published</ul><p>install guide</p></main>";
        let docs = extract_html(html, "/nested-unclosed.html", "nested", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].body, "published install guide");
        assert!(!docs[0].body.contains("draft"));
        assert!(!docs[0].body.contains("inner"));

        // Multiple unclosed inner items + stray closing tag inside nested container also restore cleanly.
        let deep = r"<main><ul><li data-pagefind-ignore>outer<ul><li>a<li>b</li></li></ul>tail<li>kept</ul></main>";
        let docs2 = extract_html(deep, "/deep.html", "deep", true);
        assert_eq!(docs2.len(), 1);
        assert_eq!(docs2[0].body, "kept");
    }

    #[test]
    fn full_whatwg_named_entities_decode_in_html_text_and_attributes() {
        let html = r#"<main><h2 id="caf&eacute;">Caf&eacute; &amp; &unknown;</h2><p>Cr&egrave;me br&ucirc;l&eacute;e &unknown;</p><h2 id="a&notanentity;">Query &amp; Params</h2><p>Body</p></main>"#;
        let docs = extract_html(html, "/menu.html", "menu", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].section, "Café & &unknown;");
        assert_eq!(docs[0].url, "/menu.html#caf%C3%A9");
        assert_eq!(docs[0].body, "Crème brûlée &unknown;");
        // Attribute values follow HTML5 rules: semicolon-less legacy prefix `&not` followed by
        // alphanumeric (`&notanentity;`) is NOT decoded inside an attribute value.
        assert_eq!(docs[1].section, "Query & Params");
        assert_eq!(docs[1].url, "/menu.html#a%26notanentity%3B");
    }

    #[test]
    fn github_slug_preserves_unicode_combining_marks() {
        // Decomposed Latin accent (`e` + U+0301) and Devanagari combining vowel signs.
        let decomposed = "Cafe\u{0301}";
        let devanagari = "हिन्दी गाइड";
        let md = format!(
            "# Guide\n\n## {decomposed}\nCoffee notes.\n\n## {devanagari}\nDevanagari guide.\n"
        );
        let docs = extract_markdown(&md, "/i18n", "i18n", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].url, format!("/i18n#{}", percent_encode_component("cafe\u{0301}")));
        assert_eq!(docs[0].url, "/i18n#cafe%CC%81");
        assert_eq!(docs[1].url, format!("/i18n#{}", percent_encode_component("हिन्दी-गाइड")));
    }

    #[test]
    fn html_cursor_handles_100k_adjacent_comments_without_stack_overflow() {
        let mut html = String::with_capacity(100_000 * 7 + 64);
        html.push_str("<main>");
        for _ in 0..100_000 {
            html.push_str("<!---->");
        }
        html.push_str("<p>Visible after comments</p></main>");

        let docs = extract_html(&html, "/comments.html", "comments", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].body, "Visible after comments");
    }

    #[test]
    fn markdown_carries_multiline_html_opening_tags_across_lines() {
        let single_line = r"<div data-pagefind-ignore>
## Draft pricing
Hidden copy.
</div>

## Public
Visible
";
        let multi_line = r"<div
  data-pagefind-ignore>
## Draft pricing
Hidden copy.
</div>

## Public
Visible
";
        let expected = extract_markdown(single_line, "/pricing", "pricing", true);
        let actual = extract_markdown(multi_line, "/pricing", "pricing", true);
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 1);
        assert_eq!(actual[0].section, "Public");
        assert_eq!(actual[0].body, "Visible");
        assert_eq!(actual[0].url, "/pricing#public");

        // Multiline quoted attribute containing `>` also resolves across lines.
        let quoted = "<div\n  title=\"a >\n  b\"\n  data-pagefind-ignore>\nSecret\n</div>\n\n## Kept\nBody\n";
        let docs = extract_markdown(quoted, "/quoted", "quoted", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].section, "Kept");
        assert_eq!(docs[0].body, "Body");
    }

    #[test]
    fn markdown_backslash_escapes_prevent_html_openers_and_backticks() {
        let md = "Write \\<script> to start a script.\n\n<script>bad secret()</script>\n\n## Install\nRun it.\n";
        let docs = extract_markdown(md, "/scripts", "scripts", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].body, "Write <script> to start a script.");
        assert!(!docs[0].body.contains("bad secret"));
        assert_eq!(docs[1].section, "Install");
        assert_eq!(docs[1].body, "Run it.");

        // Escaped backslash before a real `<script>` still skips the script, and escaped backtick
        // does not swallow a real `<script>` after it.
        let md2 = "Keep \\\\<script>hidden1</script> and \\`<script>hidden2</script> tail.";
        let docs2 = extract_markdown(md2, "/esc", "esc", true);
        assert_eq!(docs2.len(), 1);
        assert!(docs2[0].body.contains("Keep \\ and ` tail."));
        assert!(!docs2[0].body.contains("hidden1"));
        assert!(!docs2[0].body.contains("hidden2"));
    }

    #[test]
    fn html_implicitly_closes_head_when_body_content_begins() {
        let omitted =
            "<!doctype html><html><head><title>Guide</title><h1>Installation</h1><p>Run the installer.</p></html>";
        let explicit =
            "<!doctype html><html><head><title>Guide</title></head><body><h1>Installation</h1><p>Run the installer.</p></body></html>";

        let docs_omitted = extract_html(omitted, "/install.html", "install", true);
        let docs_explicit = extract_html(explicit, "/install.html", "install", true);
        assert_eq!(docs_omitted, docs_explicit);
        assert_eq!(docs_omitted.len(), 1);
        assert_eq!(docs_omitted[0].title, "Guide");
        assert_eq!(docs_omitted[0].body, "Installation Run the installer.");

        // H1 discovery without `<title>` and loose body text without a wrapper tag also close `<head>`.
        let h1_only = "<!doctype html><html><head><meta charset=\"utf-8\"><h1>Title From H1</h1><p>Body text.</p></html>";
        let docs_h1 = extract_html(h1_only, "/h1.html", "fallback", true);
        assert_eq!(docs_h1.len(), 1);
        assert_eq!(docs_h1[0].title, "Title From H1");
        assert_eq!(docs_h1[0].body, "Title From H1 Body text.");

        let loose_text = "<!doctype html><html><head><title>Loose</title>Direct body text</html>";
        let docs_loose = extract_html(loose_text, "/loose.html", "loose", true);
        assert_eq!(docs_loose.len(), 1);
        assert_eq!(docs_loose[0].title, "Loose");
        assert_eq!(docs_loose[0].body, "Direct body text");
    }

    #[test]
    fn markdown_literal_and_trailing_backslashes_with_html_terminate_cleanly() {
        let md = "Open C:\\Docs in <strong>Explorer</strong>.\nTrailing line <em>text</em>\\";
        let docs = extract_markdown(md, "/paths", "paths", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].body, "Open C:\\Docs in Explorer. Trailing line text\\");
    }

    #[cfg(unix)]
    #[test]
    fn output_paths_reject_parent_traversal_past_missing_dir_into_symlink() {
        use std::os::unix::fs::symlink;

        let root = temp_dir("missing_parent_dotdot");
        let site = root.join("site");
        let outside = root.join("outside");
        let linked = root.join("linked");
        fs::create_dir_all(&site).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(site.join("index.html"), "<title>Home</title><p>Hello</p>").unwrap();
        symlink(&outside, &linked).unwrap();

        let missing_dir = root.join("new");
        let sneaky_out = missing_dir.join("..").join("linked").join("index");
        let err = run(&SiteOptions {
            site_dir: site.clone(),
            out_dir: Some(sneaky_out),
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: None,
            json: false,
        })
        .unwrap_err();
        assert!(err.to_string().contains("symbolic link"), "{err}");
        assert!(!missing_dir.exists());
        assert!(!outside.join("index").exists());

        let sneaky_ndjson = missing_dir.join("..").join("linked").join("docs.ndjson");
        let err = run(&SiteOptions {
            site_dir: site,
            out_dir: None,
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: Some(sneaky_ndjson.display().to_string()),
            json: false,
        })
        .unwrap_err();
        assert!(err.to_string().contains("symbolic link"), "{err}");
        assert!(!missing_dir.exists());
        assert!(!outside.join("docs.ndjson").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn markdown_multiline_code_spans_prevent_html_parsing_in_title_and_body() {
        let md = "Use `the\nliteral <script>` tag.\n\n# Real Title\n\n## After\nVisible.\n";
        let docs = extract_markdown(md, "/span", "span", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].title, "Real Title");
        assert_eq!(docs[0].body, "Use the literal <script> tag.");
        assert_eq!(docs[1].section, "After");
        assert_eq!(docs[1].body, "Visible.");
    }

    #[test]
    fn markdown_indented_code_blocks_route_to_code_without_html_filtering() {
        let md = "    <script>\n    # Not Title\n    alert(1)\n    </script>\n\n# Real Title\n\n## Installation\nRun the installer.\n";
        let docs = extract_markdown(md, "/indented", "indented", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].title, "Real Title");
        assert!(docs[0].code.contains("<script>"));
        assert!(docs[0].code.contains("alert(1)"));
        assert!(!docs[0].body.contains("alert(1)"));
        assert_eq!(docs[1].section, "Installation");
        assert_eq!(docs[1].body, "Run the installer.");
    }

    #[test]
    fn html_implied_close_handles_thead_tbody_tfoot_and_nested_tables() {
        let html = "<table><thead data-pagefind-ignore><tr><th>Noise</th></tr><tbody><tr><td>Price</td></tr></tbody></table><p>Contact</p>";
        let docs = extract_html(html, "/table.html", "table", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].body, "Price Contact");
        assert!(!docs[0].body.contains("Noise"));

        // Nested table inside ignored `<thead>` must not close the outer `<thead>` early.
        let nested = "<table><thead data-pagefind-ignore><tr><th><table><tbody><tr><td>InnerNoise</td></tr></tbody></table></th></tr><tbody><tr><td>OuterPrice</td></tr></tbody></table>";
        let docs2 = extract_html(nested, "/nested-table.html", "nested", true);
        assert_eq!(docs2.len(), 1);
        assert_eq!(docs2[0].body, "OuterPrice");
        assert!(!docs2[0].body.contains("InnerNoise"));
    }

    #[test]
    fn yaml_frontmatter_strips_trailing_comments_outside_quotes_and_preserves_csharp() {
        let md1 = "---\ntitle: Getting Started # draft comment\ndescription: \"A # B\" # trailing\n---\nBody.\n";
        let docs1 = extract_markdown(md1, "/yaml1", "yaml1", true);
        assert_eq!(docs1[0].title, "Getting Started");
        assert!(docs1[0].body.contains("A # B"));
        assert!(!docs1[0].body.contains("trailing"));

        let md2 = "---\ntitle: C# Guide # v2\ndescription: 'It''s #1' # comment\n---\nBody.\n";
        let docs2 = extract_markdown(md2, "/yaml2", "yaml2", true);
        assert_eq!(docs2[0].title, "C# Guide");
        assert!(docs2[0].body.contains("It's #1"));
        assert!(!docs2[0].body.contains("comment"));
    }

    #[test]
    fn markdown_emits_later_h1_headings_in_both_section_modes_with_and_without_frontmatter() {
        let no_fm =
            "# Install Guide\n\nIntro.\n\n## Setup\nSteps.\n\n# Troubleshooting\nFix errors.\n";
        for split in [true, false] {
            let docs = extract_markdown(no_fm, "/guide", "guide", split);
            assert!(docs.iter().all(|d| d.title == "Install Guide"));
            assert!(
                docs.iter().any(|d| d.body.contains("Troubleshooting")),
                "split={split}: docs={docs:?}"
            );
        }

        let with_fm = "---\ntitle: Install Guide\n---\n# Install Guide\n\nIntro.\n\n# Troubleshooting\nFix errors.\n";
        for split in [true, false] {
            let docs = extract_markdown(with_fm, "/guide", "guide", split);
            assert!(docs.iter().all(|d| d.title == "Install Guide"));
            assert!(docs.iter().any(|d| d.body.contains("Troubleshooting")));
        }
    }

    #[test]
    fn inline_markdown_preserves_literal_punctuation_while_stripping_matched_emphasis() {
        let md = "# Guide\n\n## foo__bar\nCompute 2 * 3 with _leading and ~~unmatched, plus **bold**, *em*, _ital_, and ~~gone~~.\n";
        let docs = extract_markdown(md, "/punct", "punct", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].section, "foo__bar");
        assert_eq!(docs[0].url, "/punct#foo__bar");
        assert_eq!(
            docs[0].body,
            "Compute 2 * 3 with _leading and ~~unmatched, plus bold, em, ital, and gone."
        );
    }

    #[test]
    fn consecutive_html_article_regions_insert_word_boundary() {
        let html = "<html><body><article>Install</article><article>Upgrade</article></body></html>";
        let docs = extract_html(html, "/articles.html", "articles", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].body, "Install Upgrade");
    }

    #[test]
    fn markdown_preserves_literal_array_subscripts_while_stripping_defined_ref_links() {
        let md = "Access matrix[row][column] and read [manual][GUIDE] or [Docs][].\n\n[guide]: /docs\n[docs]: /reference\n";
        let docs = extract_markdown(md, "/arrays", "arrays", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].body, "Access matrix[row][column] and read manual or Docs.");
    }

    #[test]
    fn html_skipped_blocks_and_br_preserve_word_boundaries_while_inline_spans_do_not() {
        let nav_html = "<main>Install<nav>Menu</nav>Upgrade</main>";
        let docs1 = extract_html(nav_html, "/nav.html", "nav", true);
        assert_eq!(docs1[0].body, "Install Upgrade");

        let br_h1 = "<main><h1>Install<br data-pagefind-ignore>Guide</h1><p>Body</p></main>";
        let docs2 = extract_html(br_h1, "/br.html", "fallback", true);
        assert_eq!(docs2[0].title, "Install Guide");
        assert_eq!(docs2[0].body, "Install Guide Body");

        let inline_span = "<main>foo<span data-pagefind-ignore>x</span>bar</main>";
        let docs3 = extract_html(inline_span, "/span.html", "span", true);
        assert_eq!(docs3[0].body, "foobar");
    }

    #[test]
    fn markdown_multiline_tag_with_quoted_gt_on_first_line_matches_single_line() {
        let single = "<div title=\"a > b\" data-pagefind-ignore>Draft</div>\n\nVisible.\n";
        let multi = "<div title=\"a >\nb\" data-pagefind-ignore>Draft</div>\n\nVisible.\n";
        let expected = extract_markdown(single, "/qgt", "qgt", true);
        let actual = extract_markdown(multi, "/qgt", "qgt", true);
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 1);
        assert_eq!(actual[0].body, "Visible.");
        assert!(!actual[0].body.contains("Draft"));
    }

    #[test]
    fn markdown_multiline_tag_limit_counts_only_tag_bytes_not_trailing_paragraph() {
        for tail_len in [16_383usize, 16_384, 16_385] {
            let tail = "x".repeat(tail_len);
            let md =
                format!("<div\n  data-pagefind-ignore>Draft</div> {tail}\n\n## After\nKept.\n");
            let docs = extract_markdown(&md, "/cap", "cap", true);
            assert_eq!(docs.len(), 2, "tail_len={tail_len}");
            assert!(!docs[0].body.contains("Draft"), "tail_len={tail_len}");
            assert_eq!(docs[0].body, tail, "tail_len={tail_len}");
            assert_eq!(docs[1].section, "After");
            assert_eq!(docs[1].body, "Kept.");
        }

        // An actually oversized unfinished opening tag aborts cleanly without swallowing the page.
        let huge_attr = "a".repeat(MAX_PENDING_MD_TAG_BYTES + 64);
        let oversized = format!("<div\n  data-x=\"{huge_attr}\n\n## After\nVisible.\n");
        let docs = extract_markdown(&oversized, "/over", "over", true);
        assert!(docs.iter().any(|d| d.section == "After" && d.body == "Visible."));
    }

    #[test]
    fn markdown_unmatched_backtick_does_not_suppress_following_heading() {
        let md = "The delimiter is `\n## Installation\nRun it.\n";
        let docs = extract_markdown(md, "/tick", "tick", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].body, "The delimiter is `");
        assert_eq!(docs[1].section, "Installation");
        assert_eq!(docs[1].url, "/tick#installation");
        assert_eq!(docs[1].body, "Run it.");

        // H1 discovery also sees a heading right after an unmatched backtick.
        let md_h1 = "The delimiter is `\n# Real Heading\nBody.\n";
        let docs_h1 = extract_markdown(md_h1, "/tick-h1", "fallback", true);
        assert_eq!(docs_h1[0].title, "Real Heading");
    }

    #[test]
    fn markdown_blockquoted_fences_and_headings_parse_in_title_and_body() {
        let md =
            "> ```html\n> <script>\n> ```\n>\n> # Quoted Title\n>\n> ## Installation\n> Run it.\n";
        let docs = extract_markdown(md, "/bq", "fallback", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].title, "Quoted Title");
        assert!(docs[0].code.contains("<script>"));
        assert_eq!(docs[1].section, "Installation");
        assert_eq!(docs[1].url, "/bq#installation");
        assert_eq!(docs[1].body, "Run it.");
    }

    #[test]
    fn template_children_never_close_outer_ignored_element_in_html_or_markdown() {
        let html = "<ul><li data-pagefind-ignore><template><li>Preview</li></template>Draft</li><li>Public</li></ul>";
        let docs_html = extract_html(html, "/tmpl.html", "tmpl", true);
        assert_eq!(docs_html.len(), 1);
        assert_eq!(docs_html[0].body, "Public");
        assert!(!docs_html[0].body.contains("Draft"));
        assert!(!docs_html[0].body.contains("Preview"));

        // Nested templates with unclosed inner items also stay isolated in embedded Markdown HTML.
        let md = "<ul><li data-pagefind-ignore><template><template><li>Preview</template></template>Draft</li><li>Public</li></ul>\n";
        let docs_md = extract_markdown(md, "/tmpl", "tmpl", true);
        assert_eq!(docs_md.len(), 1);
        assert_eq!(docs_md[0].body, "Public");
        assert!(!docs_md[0].body.contains("Draft"));
        assert!(!docs_md[0].body.contains("Preview"));
    }

    #[test]
    fn html_heading_ids_starting_with_hash_are_percent_encoded_cleanly() {
        let html = r##"<main><h2 id="#include">#include</h2><p>Headers.</p><h2 id="#">Hash</h2><p>Anchor.</p></main>"##;
        let docs = extract_html(html, "/cpp.html", "cpp", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].url, "/cpp.html#%23include");
        assert_eq!(docs[0].section, "#include");
        assert_eq!(docs[1].url, "/cpp.html#%23");
        assert_eq!(docs[1].section, "Hash");
    }

    #[test]
    fn yaml_frontmatter_reads_wrapped_plain_and_quoted_titles_and_descriptions() {
        let wrapped_plain = "---\ntitle: Getting Started\n  with TalonSearch\ndescription: Fast search\n  for static sites\n---\nBody.\n";
        let single_plain = "---\ntitle: Getting Started with TalonSearch\ndescription: Fast search for static sites\n---\nBody.\n";
        assert_eq!(
            extract_markdown(wrapped_plain, "/wp", "wp", true),
            extract_markdown(single_plain, "/wp", "wp", true)
        );

        let wrapped_quoted = "---\ntitle: \"Getting Started\n  with #1 Search\" # note\ndescription: 'Fast embedded\n  search ''v2''' # note\n---\nBody.\n";
        let single_quoted = "---\ntitle: \"Getting Started with #1 Search\"\ndescription: 'Fast embedded search ''v2'''\n---\nBody.\n";
        assert_eq!(
            extract_markdown(wrapped_quoted, "/wq", "wq", true),
            extract_markdown(single_quoted, "/wq", "wq", true)
        );
    }

    #[test]
    fn markdown_escaped_html_entities_stay_literal_while_unescaped_entities_decode() {
        let md = "# Guide\n\n## Write \\&copy;\nUse \\&copy; for &copy; in docs.\n";
        let docs = extract_markdown(md, "/ent", "ent", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].section, "Write &copy;");
        assert_eq!(docs[0].body, "Use &copy; for © in docs.");
    }

    #[test]
    fn refuses_index_out_when_interrupted_rebuild_set_aside_exists() {
        let root = temp_dir("set_aside_recovery");
        let site = root.join("site");
        fs::create_dir_all(&site).unwrap();
        fs::write(site.join("index.html"), "<title>New</title><p>Replacement</p>").unwrap();

        // Create an original index at `idx`, then move it to `previous_dir(&idx)` to simulate an
        // interrupted rebuild/restore where `idx` is absent and `.idx.previous/manifest.json` holds
        // the original index.
        let idx = root.join("idx");
        let orig = TalonEngine::create_empty(&idx, site_schema(StemmerMode::English)).unwrap();
        let mut doc = Map::new();
        doc.insert("id".to_owned(), Value::String("/orig".to_owned()));
        doc.insert("title".to_owned(), Value::String("Original".to_owned()));
        doc.insert("section".to_owned(), Value::String(String::new()));
        doc.insert("code".to_owned(), Value::String(String::new()));
        doc.insert("body".to_owned(), Value::String("original recoverable body".to_owned()));
        doc.insert("url".to_owned(), Value::String("/orig".to_owned()));
        doc.insert("page_url".to_owned(), Value::String("/orig".to_owned()));
        let mapped = orig.mapper().read_doc(&doc).unwrap();
        orig.upsert_batch_live(vec![mapped]).unwrap();
        orig.compact(1).unwrap();
        drop(orig);

        let prev = talonsearch_core::previous_dir(&idx).unwrap();
        fs::rename(&idx, &prev).unwrap();
        assert!(!idx.exists());
        assert!(prev.join("manifest.json").exists());

        // `run` must refuse `--out idx` during validation without creating `idx` or harming `prev`.
        let err = run(&SiteOptions {
            site_dir: site.clone(),
            out_dir: Some(idx.clone()),
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: None,
            json: false,
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(!idx.exists());
        assert!(prev.join("manifest.json").exists());

        // `run` must also refuse `--ndjson idx` when `.idx.previous/manifest.json` exists.
        let err_ndjson = run(&SiteOptions {
            site_dir: site.clone(),
            out_dir: None,
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: Some(idx.display().to_string()),
            json: false,
        })
        .unwrap_err();
        assert_eq!(err_ndjson.kind(), io::ErrorKind::AlreadyExists);
        assert!(!idx.exists());
        assert!(prev.join("manifest.json").exists());

        // Also verify `FreshIndex::commit` re-checks set-aside right before publication.
        let idx2 = root.join("idx2");
        let staged = FreshIndex::create(&idx2, StemmerMode::English).unwrap();
        let prev2 = talonsearch_core::previous_dir(&idx2).unwrap();
        fs::create_dir_all(&prev2).unwrap();
        fs::write(prev2.join("manifest.json"), "{}").unwrap();
        let err2 = staged.commit().unwrap_err();
        assert_eq!(err2.kind(), io::ErrorKind::AlreadyExists);
        assert!(!idx2.exists());

        // And verify `StagedNdjson::commit` re-checks set-aside right before publication.
        let idx3 = root.join("idx3");
        let staged_ndjson = StagedNdjson::prepare(&idx3).unwrap();
        let prev3 = talonsearch_core::previous_dir(&idx3).unwrap();
        fs::create_dir_all(&prev3).unwrap();
        fs::write(prev3.join("manifest.json"), "{}").unwrap();
        let err3 = staged_ndjson.commit().unwrap_err();
        assert_eq!(err3.kind(), io::ErrorKind::AlreadyExists);
        assert!(!idx3.exists());

        // Restoring the original index from `prev` still recovers the original document intact.
        fs::rename(&prev, &idx).unwrap();
        let recovered = TalonEngine::open(&idx).unwrap();
        assert_eq!(recovered.sizes().documents, 1);
        drop(recovered);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn literal_blockquote_inside_code_fence_does_not_close_enclosing_fence() {
        let md = "# Guide\n\n```markdown\n> ```\n> # Not Heading\n```\n\n## Next\nVisible.\n";
        let docs = extract_markdown(md, "/fence-bq", "fallback", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].title, "Guide");
        assert!(docs[0].code.contains("> ```"));
        assert!(docs[0].code.contains("> # Not Heading"));
        assert_eq!(docs[1].section, "Next");
        assert_eq!(docs[1].body, "Visible.");
    }

    #[test]
    fn list_item_fenced_code_block_closes_cleanly_before_next_section() {
        let md = "# Guide\n\n- ```sh\n  echo hello\n  ```\n\n## Deployment\nShip it.\n";
        let docs = extract_markdown(md, "/list-fence", "fallback", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].title, "Guide");
        assert_eq!(docs[0].code, "echo hello");
        assert_eq!(docs[1].section, "Deployment");
        assert_eq!(docs[1].url, "/list-fence#deployment");
        assert_eq!(docs[1].body, "Ship it.");
    }

    #[test]
    fn inline_html_at_paragraph_start_preserves_multiline_code_spans() {
        let md = "<em>Example:</em> use `the\nliteral <script>` tag.\n\n# Real Title\n\n## After\nVisible.\n";
        let docs = extract_markdown(md, "/inline-html", "fallback", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].title, "Real Title");
        assert_eq!(docs[0].body, "Example: use the literal <script> tag.");
        assert_eq!(docs[1].section, "After");
        assert_eq!(docs[1].body, "Visible.");
    }

    #[test]
    fn bracketed_notices_and_footnotes_stay_searchable_while_link_defs_define_refs() {
        let md = "[Warning]: Never disconnect the power.\n\n[^power]: Disconnect the power first.\n\nSee [docs][manual].\n\n[manual]: /guide \"Guide\"\n";
        let docs = extract_markdown(md, "/notices", "notices", true);
        assert_eq!(docs.len(), 1);
        assert!(docs[0].body.contains("[Warning]: Never disconnect the power."));
        assert!(docs[0].body.contains("[^power]: Disconnect the power first."));
        assert!(docs[0].body.contains("See docs."));
        assert!(!docs[0].body.contains("/guide"));
    }

    #[test]
    fn html_hidden_attribute_skips_hidden_main_and_hidden_subtrees() {
        let html =
            "<main hidden>Old guide</main><main><h1>Installation</h1><p hidden>Draft</p>Run setup.</main>";
        let docs = extract_html(html, "/install.html", "fallback", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].title, "Installation");
        assert_eq!(docs[0].body, "Installation Run setup.");
        assert!(!docs[0].body.contains("Old guide"));
        assert!(!docs[0].body.contains("Draft"));

        // `hidden="until-found"` stays searchable per HTML5 find-in-page rules, while `hidden` in
        // embedded Markdown HTML is also skipped.
        let until_found =
            "<main><div hidden=\"until-found\">Findable</div><div hidden>Hidden</div></main>";
        let docs2 = extract_html(until_found, "/uf.html", "uf", true);
        assert_eq!(docs2[0].body, "Findable");

        let md = "<div hidden>Secret note</div>\n\nVisible copy.\n";
        let docs_md = extract_markdown(md, "/md-hidden", "md", true);
        assert_eq!(docs_md[0].body, "Visible copy.");
    }

    #[test]
    fn markdown_inline_link_titles_and_destinations_are_opaque_to_html_filtering() {
        let md = "See [<em>guide</em>](/guide \"The <script> element\") and <script>bad()</script> [spec](</a b> 'A <style> note') or [api](/api (Use <div> here)).\n\n## Install\nRun it.\n";
        let docs = extract_markdown(md, "/links", "links", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].body, "See guide and spec or api.");
        assert!(!docs[0].body.contains("bad"));
        assert_eq!(docs[1].section, "Install");
        assert_eq!(docs[1].url, "/links#install");
        assert_eq!(docs[1].body, "Run it.");
    }

    #[test]
    fn markdown_headings_on_list_markers_extract_title_and_preserve_slug_order() {
        let md = "- # Title\n\n- ## Installation\nFirst steps.\n\n## Installation\nSecond steps.\n";
        let docs = extract_markdown(md, "/list-headings", "fallback", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].title, "Title");
        assert_eq!(docs[0].section, "Installation");
        assert_eq!(docs[0].url, "/list-headings#installation");
        assert_eq!(docs[0].body, "First steps.");
        assert_eq!(docs[1].title, "Title");
        assert_eq!(docs[1].section, "Installation");
        assert_eq!(docs[1].url, "/list-headings#installation-1");
        assert_eq!(docs[1].body, "Second steps.");
    }

    #[test]
    fn unclosed_list_item_code_fence_closes_when_dedenting_out_of_list_item() {
        let md = "- ```sh\n  echo hello\n\n# Real Title\n\n## Deployment\nRun it.\n";
        let docs = extract_markdown(md, "/list-dedent", "fallback", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].title, "Real Title");
        assert_eq!(docs[0].code, "echo hello");
        assert_eq!(docs[1].section, "Deployment");
        assert_eq!(docs[1].url, "/list-dedent#deployment");
        assert_eq!(docs[1].body, "Run it.");
    }

    #[test]
    fn html_implied_close_handles_ignored_optgroup_at_sibling_optgroup_and_select_end() {
        let html = r#"<main><select><optgroup label="Old" data-pagefind-ignore><option>Legacy<optgroup label="Current"><option>Stable</select><h2 id="install">Install</h2>Run setup.</main>"#;
        let docs = extract_html(html, "/select.html", "select", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].body, "Stable");
        assert!(!docs[0].body.contains("Legacy"));
        assert_eq!(docs[1].section, "Install");
        assert_eq!(docs[1].url, "/select.html#install");
        assert_eq!(docs[1].body, "Run setup.");

        // Ignored `<optgroup>` directly before `</select>` also closes cleanly.
        let html2 = r#"<main><select><optgroup label="Old" data-pagefind-ignore><option>Legacy</select><p>After select.</p></main>"#;
        let docs2 = extract_html(html2, "/select2.html", "select2", true);
        assert_eq!(docs2.len(), 1);
        assert_eq!(docs2[0].body, "After select.");
        assert!(!docs2[0].body.contains("Legacy"));
    }

    #[test]
    fn container_stack_closes_tilde_list_fence_and_keeps_nested_list_headings_as_h2() {
        // Review 6 ref 213bc9: unclosed `~~~sh` inside a list item closes when dedenting.
        let tilde_md = "- ~~~sh\n  echo yes\n\n## Release\nShip it.\n";
        let docs = extract_markdown(tilde_md, "/rel", "rel", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].code, "echo yes");
        assert_eq!(docs[1].section, "Release");
        assert_eq!(docs[1].url, "/rel#release");
        assert_eq!(docs[1].body, "Ship it.");

        // Converse of ref 213bc9: 4-space-indented `## Install` continuing a nested list item is
        // classified as an H2 heading (relative to remaining indentation), not indented code.
        let nested_md =
            "- outer\n  - inner\n\n    ## Install\n    Nested body.\n\n## Install\nTop body.\n";
        let docs2 = extract_markdown(nested_md, "/nested-h2", "nested", true);
        let urls: Vec<&str> = docs2.iter().map(|d| d.url.as_str()).collect();
        assert_eq!(urls, vec!["/nested-h2", "/nested-h2#install", "/nested-h2#install-1"]);
        assert_eq!(docs2[1].section, "Install");
        assert_eq!(docs2[1].body, "Nested body.");
        assert_eq!(docs2[2].section, "Install");
        assert_eq!(docs2[2].body, "Top body.");
    }

    #[test]
    fn multiline_link_ref_defs_consume_titles_before_html_filtering_and_fallback_per_commonmark() {
        // Review 6 ref a93201: multiline link ref def keeps `<script>` title out of `MdHtmlFilter`
        // and body, resolves shortcut `[manual]`, and emits `Install` + `Run setup.`.
        let md = "See [manual].\n\n[manual]: /guide\n  \"The <script> element\"\n\n## Install\nRun setup.\n";
        let docs = extract_markdown(md, "/ref-title", "ref", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].body, "See manual.");
        assert!(!docs[0].body.contains("script"));
        assert_eq!(docs[1].section, "Install");
        assert_eq!(docs[1].url, "/ref-title#install");
        assert_eq!(docs[1].body, "Run setup.");

        // Destination on line 2 and title on line 3.
        let md3 =
            "Read [manual].\n\n[manual]:\n  /guide\n  \"The <script> element\"\n\n## Next\nOk.\n";
        let docs3 = extract_markdown(md3, "/ref3", "ref3", true);
        assert_eq!(docs3.len(), 2);
        assert_eq!(docs3[0].body, "Read manual.");
        assert_eq!(docs3[1].section, "Next");
        assert_eq!(docs3[1].body, "Ok.");

        // CommonMark § 4.7: trailing garbage on title line falls back to destination-only ref def,
        // leaving the garbage line as normal body text.
        let md_fb =
            "Read [manual].\n\n[manual]: /guide\n  \"The title\" trailing text\n\n## Next\nOk.\n";
        let docs_fb = extract_markdown(md_fb, "/ref-fb", "ref-fb", true);
        assert_eq!(docs_fb.len(), 2);
        assert!(docs_fb[0].body.contains("Read manual."));
        assert!(docs_fb[0].body.contains("\"The title\" trailing text"));
        assert!(!docs_fb[0].body.contains("/guide"));
        assert_eq!(docs_fb[1].section, "Next");
        assert_eq!(docs_fb[1].body, "Ok.");
    }

    #[test]
    fn container_stack_is_linear_on_deeply_nested_blockquotes_and_lists() {
        let mut md = String::new();
        for _ in 0..2_000 {
            md.push_str("> ");
        }
        md.push_str("Deep quote\n\n");
        for _ in 0..2_000 {
            md.push_str("- ");
        }
        md.push_str("Deep list\n\n");
        // Matched deeply nested brackets with a nonempty link-definition table must stay O(N).
        md.push_str("[ref]: /docs\n\n");
        for _ in 0..10_000 {
            md.push('[');
        }
        md.push_str("ref");
        for _ in 0..10_000 {
            md.push(']');
        }
        md.push_str("\n\n");
        // Repeated unclosed inline link openers with a trailing `)` must also stay O(N).
        for _ in 0..5_000 {
            md.push_str("[a](");
        }
        md.push_str(")\n");

        let started = Instant::now();
        let docs = extract_markdown(&md, "/deep-containers", "deep", true);
        assert_eq!(docs.len(), 1);
        assert!(docs[0].body.contains("Deep quote"));
        assert!(docs[0].body.contains("Deep list"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "deeply nested containers/brackets took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn markdown_multiline_html_tag_closing_on_standalone_gt_works_top_level_and_in_blockquote() {
        let single_top = "<div data-pagefind-ignore>\nDraft notes\n</div>\n\nVisible.\n";
        let multi_top = "<div\n  data-pagefind-ignore\n>\nDraft notes\n</div>\n\nVisible.\n";
        let expected_top = extract_markdown(single_top, "/gt", "gt", true);
        let actual_top = extract_markdown(multi_top, "/gt", "gt", true);
        assert_eq!(actual_top, expected_top);
        assert_eq!(actual_top.len(), 1);
        assert_eq!(actual_top[0].body, "Visible.");
        assert!(!actual_top[0].body.contains("Draft notes"));

        let single_bq = "> <div data-pagefind-ignore>\n> Draft notes\n> </div>\n>\n> Visible.\n";
        let multi_bq =
            "> <div\n>   data-pagefind-ignore\n> >\n> Draft notes\n> </div>\n>\n> Visible.\n";
        let expected_bq = extract_markdown(single_bq, "/gt-bq", "gt-bq", true);
        let actual_bq = extract_markdown(multi_bq, "/gt-bq", "gt-bq", true);
        assert_eq!(actual_bq, expected_bq);
        assert_eq!(actual_bq.len(), 1);
        assert_eq!(actual_bq[0].body, "Visible.");
        assert!(!actual_bq[0].body.contains("Draft notes"));
    }

    #[test]
    fn markdown_html_pre_code_and_blocks_never_reclassify_as_markdown_headings() {
        let md = "<pre><code>## Install</code></pre>\n\n## Real\nBody.\n";
        let docs = extract_markdown(md, "/pre-md", "pre", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].url, "/pre-md");
        assert_eq!(docs[0].code, "## Install");
        assert!(!docs[0].body.contains("## Install"));
        assert_eq!(docs[1].section, "Real");
        assert_eq!(docs[1].url, "/pre-md#real");
        assert_eq!(docs[1].body, "Body.");

        // Multiline `<pre><code>` and plain HTML block `<div>## NotHeading</div>` also stay
        // out of heading classification.
        let multi = "<pre><code>\n## Fake1\n```sh\n</code></pre>\n\n<div>## Fake2</div>\n\n## Real\nBody.\n";
        let docs2 = extract_markdown(multi, "/pre-multi", "pre", true);
        assert_eq!(docs2.len(), 2);
        assert!(docs2[0].code.contains("## Fake1"));
        assert!(docs2[0].code.contains("```sh"));
        assert!(docs2[0].body.contains("## Fake2"));
        assert_eq!(docs2[1].section, "Real");
        assert_eq!(docs2[1].url, "/pre-multi#real");
    }

    #[test]
    fn markdown_inline_links_share_validated_tail_boundaries_for_titles_and_invalid_dests() {
        let md =
            "Read [Guide](/guide \"Using ) in an expression\") and keep [Guide](two words) intact.\n";
        let docs = extract_markdown(md, "/link-tail", "links", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].body, "Read Guide and keep [Guide](two words) intact.");
    }

    #[test]
    fn markdown_ordered_sibling_items_allow_headings_and_fences_while_paragraph_interruption_requires_1(
    ) {
        let md = "1. Prepare\n2. ## Install\n   Run setup.\n";
        let docs = extract_markdown(md, "/ord", "ord", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].body, "Prepare");
        assert_eq!(docs[1].section, "Install");
        assert_eq!(docs[1].url, "/ord#install");
        assert_eq!(docs[1].body, "Run setup.");

        let fence_md = "1. Prepare\n2. ```sh\n   echo hello\n   ```\n";
        let docs_fence = extract_markdown(fence_md, "/ord-fence", "ord", true);
        assert_eq!(docs_fence.len(), 1);
        assert_eq!(docs_fence[0].body, "Prepare");
        assert_eq!(docs_fence[0].code, "echo hello");

        // Outside an active list, `2.` cannot interrupt a paragraph per CommonMark § 5.2.
        let para_md = "Intro line.\n2. ## Not A Heading\n";
        let docs_para = extract_markdown(para_md, "/ord-para", "ord", true);
        assert_eq!(docs_para.len(), 1);
        assert_eq!(docs_para[0].url, "/ord-para");
        assert_eq!(docs_para[0].body, "Intro line. 2. ## Not A Heading");
    }

    #[test]
    fn markdown_multiline_link_ref_labels_resolve_and_omit_definition_before_html_filtering() {
        let md = "[API\nguide]: /manual \"The <script> element\"\n\nSee [API guide].\n\n## Install\nRun setup.\n";
        let docs = extract_markdown(md, "/ml-label", "ml", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].body, "See API guide.");
        assert!(!docs[0].body.contains("/manual"));
        assert!(!docs[0].body.contains("script"));
        assert_eq!(docs[1].section, "Install");
        assert_eq!(docs[1].url, "/ml-label#install");
        assert_eq!(docs[1].body, "Run setup.");
    }

    #[test]
    fn markdown_dedented_fence_reprocesses_line_as_new_outer_fence() {
        let md = "> ~~~\n> quoted example\n~~~\n## literal code\n~~~\n## Real\nBody.\n";
        let docs = extract_markdown(md, "/reproc-fence", "fence", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].url, "/reproc-fence");
        assert!(docs[0].code.contains("quoted example"));
        assert!(docs[0].code.contains("## literal code"));
        assert_eq!(docs[1].section, "Real");
        assert_eq!(docs[1].url, "/reproc-fence#real");
        assert_eq!(docs[1].body, "Body.");
    }

    #[test]
    fn html_and_markdown_close_ignored_p_on_figure_and_details_end_tags() {
        for container in ["figure", "details"] {
            let html = format!(
                "<main><{container}><p hidden><span>Draft</span>More</{container}><a href=\"guide\">Read the guide</a></main>"
            );
            let docs_html = extract_html(&html, "/p-close.html", "p-close", true);
            assert_eq!(docs_html.len(), 1, "container={container}");
            assert_eq!(docs_html[0].body, "Read the guide", "container={container}");
            assert!(!docs_html[0].body.contains("Draft"), "container={container}");
            assert!(!docs_html[0].body.contains("More"), "container={container}");

            let md = format!(
                "<{container}><p hidden><span>Draft</span>More</{container}><a href=\"guide\">Read the guide</a>\n"
            );
            let docs_md = extract_markdown(&md, "/p-close", "p-close", true);
            assert_eq!(docs_md.len(), 1, "container={container}");
            assert_eq!(docs_md[0].body, "Read the guide", "container={container}");
            assert!(!docs_md[0].body.contains("Draft"), "container={container}");
            assert!(!docs_md[0].body.contains("More"), "container={container}");
        }
    }

    #[test]
    fn refuses_out_colliding_with_persisted_daemon_alias_early_and_at_publish() {
        let root = temp_dir("alias_collision");
        let site = root.join("site");
        let data = root.join("data");
        fs::create_dir_all(&site).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(site.join("index.html"), "<title>Docs</title><p>Hello</p>").unwrap();

        let aliases_path = data.join("aliases.json");
        let persisted = r#"{"docs":"docs_v2"}"#;
        fs::write(&aliases_path, persisted).unwrap();

        // 1. Preflight validation rejects `--out data/docs` and case-variant `--out data/DOCS_V2`.
        for target in [data.join("docs"), data.join("DOCS_V2")] {
            let err = run(&SiteOptions {
                site_dir: site.clone(),
                out_dir: Some(target.clone()),
                base_url: None,
                exclude: vec![],
                language: StemmerMode::English,
                sections: true,
                ndjson: None,
                json: false,
            })
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
            assert!(!target.exists());
            assert_eq!(fs::read_to_string(&aliases_path).unwrap(), persisted);
        }

        // 2. Concurrent alias persisted before `FreshIndex::publish` is also refused under lock.
        let _ = fs::remove_file(&aliases_path);
        let docs_out = data.join("docs");
        let staged = FreshIndex::create(&docs_out, StemmerMode::English).unwrap();
        fs::write(&aliases_path, persisted).unwrap();
        let err = staged.publish().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert!(!docs_out.exists());
        assert_eq!(fs::read_to_string(&aliases_path).unwrap(), persisted);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_missing_ancestor_destinations_when_ancestor_has_set_aside_index() {
        let root = temp_dir("ancestor_set_aside");
        let site = root.join("site");
        fs::create_dir_all(&site).unwrap();
        fs::write(site.join("index.html"), "<title>New</title><p>Replacement</p>").unwrap();

        let idx = root.join("idx");
        let orig = TalonEngine::create_empty(&idx, site_schema(StemmerMode::English)).unwrap();
        drop(orig);
        let prev = talonsearch_core::previous_dir(&idx).unwrap();
        fs::rename(&idx, &prev).unwrap();
        assert!(!idx.exists());

        // Both `--ndjson idx/pages.ndjson` and `--out idx/site` must fail without creating `idx`.
        let err_ndjson = run(&SiteOptions {
            site_dir: site.clone(),
            out_dir: None,
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: Some(idx.join("pages.ndjson").display().to_string()),
            json: false,
        })
        .unwrap_err();
        assert_eq!(err_ndjson.kind(), io::ErrorKind::AlreadyExists, "{err_ndjson}");
        assert!(!idx.exists());

        let err_out = run(&SiteOptions {
            site_dir: site,
            out_dir: Some(idx.join("site")),
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: None,
            json: false,
        })
        .unwrap_err();
        assert_eq!(err_out.kind(), io::ErrorKind::AlreadyExists, "{err_out}");
        assert!(!idx.exists());

        // Recovery still succeeds because `idx` remained absent.
        fs::rename(&prev, &idx).unwrap();
        let recovered = TalonEngine::open(&idx).unwrap();
        drop(recovered);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn oversized_complete_multiline_ignored_html_tags_never_leak_attrs_or_draft_text() {
        for pad_len in [MAX_PENDING_MD_TAG_BYTES - 128, MAX_PENDING_MD_TAG_BYTES, 20_000] {
            let style = "a".repeat(pad_len);
            // Ignore attribute before the oversized attribute.
            let md_before = format!(
                "<div data-pagefind-ignore\n  style=\"{style}\">Draft secret</div>\n\nVisible copy.\n"
            );
            let docs_before = extract_markdown(&md_before, "/big1", "big1", true);
            assert_eq!(docs_before.len(), 1, "pad_len={pad_len}");
            assert_eq!(docs_before[0].body, "Visible copy.", "pad_len={pad_len}");
            assert!(!docs_before[0].body.contains("Draft"), "pad_len={pad_len}");
            assert!(!docs_before[0].body.contains("style="), "pad_len={pad_len}");

            // Ignore attribute after the oversized attribute.
            let md_after = format!(
                "<div\n  style=\"{style}\"\n  data-pagefind-ignore>Draft secret</div>\n\nVisible copy.\n"
            );
            let docs_after = extract_markdown(&md_after, "/big2", "big2", true);
            assert_eq!(docs_after.len(), 1, "pad_len={pad_len}");
            assert_eq!(docs_after[0].body, "Visible copy.", "pad_len={pad_len}");
            assert!(!docs_after[0].body.contains("Draft"), "pad_len={pad_len}");
            assert!(!docs_after[0].body.contains("style="), "pad_len={pad_len}");
        }
    }

    #[test]
    fn commonmark_html_blocks_keep_inner_headings_and_fences_as_html_not_markdown() {
        let md = "<div>\n## Literal\n</div>\n\n## Real\nBody.\n";
        let docs = extract_markdown(md, "/html-blk", "blk", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].url, "/html-blk");
        assert!(docs[0].body.contains("Literal"));
        assert_eq!(docs[1].section, "Real");
        assert_eq!(docs[1].url, "/html-blk#real");
        assert_eq!(docs[1].body, "Body.");

        // A fence-looking line inside `<div>` must not consume subsequent Markdown as code.
        let fence_md = "<div>\n```sh\nnot a fence\n</div>\n\n## Real\nBody.\n";
        let docs2 = extract_markdown(fence_md, "/html-blk-fence", "blk", true);
        assert_eq!(docs2.len(), 2);
        assert_eq!(docs2[0].code, "");
        assert_eq!(docs2[1].section, "Real");
        assert_eq!(docs2[1].url, "/html-blk-fence#real");
        assert_eq!(docs2[1].body, "Body.");
    }

    #[test]
    fn markdown_full_ref_link_with_html_like_label_is_protected_before_and_after_definition() {
        let def_after =
            "Read [script element][<script>].\n\n## Install\nRun setup.\n\n[<script>]: /api\n";
        let def_before =
            "[<script>]: /api\n\nRead [script element][<script>].\n\n## Install\nRun setup.\n";

        let docs_after = extract_markdown(def_after, "/ref-html", "ref", true);
        let docs_before = extract_markdown(def_before, "/ref-html", "ref", true);
        assert_eq!(docs_after, docs_before);
        assert_eq!(docs_after.len(), 2);
        assert_eq!(docs_after[0].body, "Read script element.");
        assert_eq!(docs_after[1].section, "Install");
        assert_eq!(docs_after[1].url, "/ref-html#install");
        assert_eq!(docs_after[1].body, "Run setup.");
    }

    #[test]
    fn failing_ndjson_stdout_flush_leaves_out_absent_and_allows_clean_retry() {
        struct FailOnFlush;
        impl Write for FailOnFlush {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::new(io::ErrorKind::WriteZero, "simulated /dev/full"))
            }
        }

        struct SharedBuf(Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let root = temp_dir("ndjson_flush_fail");
        let site = root.join("site");
        let out = root.join("idx");
        fs::create_dir_all(&site).unwrap();
        fs::write(site.join("index.html"), "<title>Home</title><p>Hello world</p>").unwrap();

        let opts = SiteOptions {
            site_dir: site,
            out_dir: Some(out.clone()),
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: Some("-".to_owned()),
            json: false,
        };

        let err = run_with_ndjson_stdout(&opts, Box::new(FailOnFlush)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WriteZero);
        assert!(!out.exists(), "failed NDJSON flush must not publish --out index");

        // Retrying with a working sink publishes both outputs cleanly.
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let res = run_with_ndjson_stdout(&opts, Box::new(SharedBuf(Arc::clone(&captured))));
        assert!(res.is_ok(), "retry failed: {res:?}");
        assert!(out.join("manifest.json").exists());
        let eng = TalonEngine::open(&out).unwrap();
        assert_eq!(eng.sizes().documents, 1);
        drop(eng);
        let ndjson_text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        assert!(ndjson_text.contains("Hello world"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn indented_fenced_code_blocks_strip_up_to_opener_indent_top_level_and_in_list() {
        let top_level = "  ```python\n  if ok:\n      run()\n  ```\n";
        let docs_top = extract_markdown(top_level, "/py-top", "py", true);
        assert_eq!(docs_top.len(), 1);
        assert_eq!(docs_top[0].code, "if ok:\n    run()");

        let in_list = "- item\n\n    ```python\n    if ok:\n        run()\n    ```\n";
        let docs_list = extract_markdown(in_list, "/py-list", "py", true);
        assert_eq!(docs_list.len(), 1);
        assert_eq!(docs_list[0].code, "if ok:\n    run()");
    }

    #[test]
    fn markdown_pre_preserves_interior_blank_lines_identically_to_html_pre() {
        let pre = "<pre><code>A\n\nB\n\n\nC</code></pre>";
        let html = format!("<main>{pre}</main>");
        let md = format!("{pre}\n");

        let docs_html = extract_html(&html, "/pre", "pre", true);
        let docs_md = extract_markdown(&md, "/pre", "pre", true);
        assert_eq!(docs_html.len(), 1);
        assert_eq!(docs_md.len(), 1);
        assert_eq!(docs_md[0].code, docs_html[0].code);
        assert_eq!(docs_md[0].code, "A\n\nB\n\n\nC");
    }

    #[test]
    fn setext_headings_recognize_paragraphs_with_unmatched_backticks() {
        let md = "Use a literal ` here\n===\n\nUse a literal ` here\n---\nBody text.\n";
        let docs = extract_markdown(md, "/setext", "fallback", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].title, "Use a literal ` here");
        assert_eq!(docs[0].section, "Use a literal ` here");
        assert_eq!(docs[0].body, "Body text.");
        assert_eq!(docs[0].url, "/setext#use-a-literal--here-1");
    }

    #[test]
    fn refuses_reserved_daemon_and_cli_destination_paths_and_ancestors() {
        let root = temp_dir("reserved_dests");
        let site = root.join("site");
        let data = root.join("data");
        fs::create_dir_all(&site).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(site.join("index.html"), "<title>Docs</title><p>Hello</p>").unwrap();

        // `--ndjson data/aliases.json` must fail before creating `aliases.json`.
        let aliases_path = data.join("aliases.json");
        let err_aliases = run(&SiteOptions {
            site_dir: site.clone(),
            out_dir: None,
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: Some(aliases_path.display().to_string()),
            json: false,
        })
        .unwrap_err();
        assert_eq!(err_aliases.kind(), io::ErrorKind::InvalidInput, "{err_aliases}");
        assert!(!aliases_path.exists());

        // `--out data/.products.next` and missing reserved ancestors like
        // `--ndjson data/.products.previous/docs.ndjson` must also fail cleanly.
        for bad_out in [
            data.join(".products.next"),
            data.join(".aliases-coord.lock"),
            data.join(".talonsearchd.lock"),
            data.join("aliases.lock"),
        ] {
            let err = run(&SiteOptions {
                site_dir: site.clone(),
                out_dir: Some(bad_out.clone()),
                base_url: None,
                exclude: vec![],
                language: StemmerMode::English,
                sections: true,
                ndjson: None,
                json: false,
            })
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad_out:?}: {err}");
            assert!(!bad_out.exists());
        }

        let bad_ancestor = data.join(".products.previous").join("docs.ndjson");
        let err_anc = run(&SiteOptions {
            site_dir: site,
            out_dir: None,
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: Some(bad_ancestor.display().to_string()),
            json: false,
        })
        .unwrap_err();
        assert_eq!(err_anc.kind(), io::ErrorKind::InvalidInput, "{err_anc}");
        assert!(!data.join(".products.previous").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn html_block_does_not_interpret_markdown_backticks_while_prose_code_spans_stay_literal() {
        let md = "<div>Use `<span hidden>draft</span>` here.</div>\n\nOutside `<span hidden>literal</span>` stays.\n";
        let docs = extract_markdown(md, "/html-bt", "bt", true);
        assert_eq!(docs.len(), 1);
        assert!(docs[0].body.contains("Use `` here."), "body={:?}", docs[0].body);
        assert!(!docs[0].body.contains("draft"), "body={:?}", docs[0].body);
        assert!(
            docs[0].body.contains("Outside <span hidden>literal</span> stays."),
            "body={:?}",
            docs[0].body
        );
    }

    #[test]
    fn lazy_paragraph_continuation_retains_list_container_for_following_fence_and_setext_heading() {
        let md = "- intro\ncontinued\n  ```py\n  pass\noutside\n## Install\nRun setup.\n";
        let docs = extract_markdown(md, "/lazy-list", "lazy", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].url, "/lazy-list");
        assert_eq!(docs[0].code, "pass");
        assert!(docs[0].body.contains("intro continued"), "body={:?}", docs[0].body);
        assert!(docs[0].body.contains("outside"), "body={:?}", docs[0].body);
        assert_eq!(docs[1].section, "Install");
        assert_eq!(docs[1].url, "/lazy-list#install");
        assert_eq!(docs[1].body, "Run setup.");

        // Setext heading after a lazy continuation inside a list retains the list container.
        let setext_md = "- intro\ncontinued\n  ---\n  ```sh\n  echo ok\noutside\n## Next\nDone.\n";
        let docs2 = extract_markdown(setext_md, "/lazy-setext", "lazy", true);
        assert_eq!(docs2.len(), 2);
        assert_eq!(docs2[0].section, "intro continued");
        assert_eq!(docs2[0].url, "/lazy-setext#intro-continued");
        assert_eq!(docs2[0].code, "echo ok");
        assert_eq!(docs2[0].body, "outside");
        assert_eq!(docs2[1].section, "Next");
        assert_eq!(docs2[1].url, "/lazy-setext#next");
        assert_eq!(docs2[1].body, "Done.");
    }

    #[test]
    fn refuses_core_managed_index_files_inside_existing_index_dir_while_allowing_ordinary_ndjson() {
        let root = temp_dir("core_index_files");
        let site = root.join("site");
        let idx = root.join("idx");
        fs::create_dir_all(&site).unwrap();
        fs::write(site.join("index.html"), "<title>Docs</title><p>Hello</p>").unwrap();

        let eng = TalonEngine::create_empty(&idx, site_schema(StemmerMode::English)).unwrap();
        let mut doc = Map::new();
        doc.insert("id".to_owned(), Value::String("/seed".to_owned()));
        doc.insert("title".to_owned(), Value::String("Seed".to_owned()));
        doc.insert("section".to_owned(), Value::String(String::new()));
        doc.insert("code".to_owned(), Value::String(String::new()));
        doc.insert("body".to_owned(), Value::String("seed body".to_owned()));
        doc.insert("url".to_owned(), Value::String("/seed".to_owned()));
        doc.insert("page_url".to_owned(), Value::String("/seed".to_owned()));
        let mapped = eng.mapper().read_doc(&doc).unwrap();
        eng.upsert_batch_live(vec![mapped]).unwrap();
        eng.compact(1).unwrap();
        drop(eng);
        fs::create_dir_all(idx.join("private")).unwrap();

        // Any destination inside an existing index directory (top-level `l0.wal.tmp`,
        // `manifest.json.tmp`, segment interior `seg_1/docstore.123`, `private/primary.sync.tmp`)
        // must be refused before writing.
        for bad in [
            idx.join("l0.wal.tmp"),
            idx.join("manifest.json.tmp"),
            idx.join("seg_1").join("docstore.123"),
            idx.join("private").join("primary.sync.tmp"),
        ] {
            let err = run(&SiteOptions {
                site_dir: site.clone(),
                out_dir: None,
                base_url: None,
                exclude: vec![],
                language: StemmerMode::English,
                sections: true,
                ndjson: Some(bad.display().to_string()),
                json: false,
            })
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad:?}: {err}");
            assert!(!bad.exists());
        }

        // CLI/daemon staging and backup/restore/rebuild/alias-temp destinations must also be refused.
        for bad_op in [
            root.join(".products.backup"),
            root.join(".products.backup.json"),
            root.join(".products.restore"),
            root.join(".products.rebuild"),
            root.join("aliases.json.tmp"),
        ] {
            let err = run(&SiteOptions {
                site_dir: site.clone(),
                out_dir: None,
                base_url: None,
                exclude: vec![],
                language: StemmerMode::English,
                sections: true,
                ndjson: Some(bad_op.display().to_string()),
                json: false,
            })
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad_op:?}: {err}");
            assert!(!bad_op.exists());
        }

        // A neighboring ordinary export beside `idx` succeeds and survives compaction/reopen.
        let ok_ndjson = root.join("docs.ndjson");
        run(&SiteOptions {
            site_dir: site,
            out_dir: None,
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: Some(ok_ndjson.display().to_string()),
            json: false,
        })
        .unwrap();
        assert!(ok_ndjson.exists());
        let reopened = TalonEngine::open(&idx).unwrap();
        reopened.compact(1).unwrap();
        drop(reopened);
        assert!(ok_ndjson.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nested_attribute_free_custom_element_preserves_skip_depth_while_placeholders_stay_literal() {
        let md = "<div><widget-panel hidden><widget-panel>inner</widget-panel>draft</widget-panel>visible</div>\n\nPass <site-dir> on the CLI.\n";
        let docs = extract_markdown(md, "/custom-skip", "custom", true);
        assert_eq!(docs.len(), 1);
        assert!(docs[0].body.contains("visible"), "body={:?}", docs[0].body);
        assert!(!docs[0].body.contains("inner"), "body={:?}", docs[0].body);
        assert!(!docs[0].body.contains("draft"), "body={:?}", docs[0].body);
        assert!(docs[0].body.contains("Pass <site-dir> on the CLI."), "body={:?}", docs[0].body);
    }

    #[test]
    fn unfinished_inline_tag_in_paragraph_never_swallows_following_heading_or_code() {
        let md = "Use <script in the following examples.\n\n## Install\n\n```sh\nrun\n```\n";
        let docs = extract_markdown(md, "/unclosed-inline", "unclosed", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].body, "Use <script in the following examples.");
        assert_eq!(docs[1].section, "Install");
        assert_eq!(docs[1].url, "/unclosed-inline#install");
        assert_eq!(docs[1].code, "run");
    }

    #[test]
    fn refuses_destinations_inside_existing_recovery_or_staging_dir_and_preserves_config_recover() {
        let root = temp_dir("existing_recovery_ancestor");
        let site = root.join("site");
        let data = root.join("data");
        fs::create_dir_all(&site).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(site.join("index.html"), "<title>Docs</title><p>Hello</p>").unwrap();

        let cfg_path = root.join("talonsearch.json");
        fs::write(
            &cfg_path,
            r#"{"data_dir":"data","indexes":{"products":{"fields":{"title":"title"}}}}"#,
        )
        .unwrap();
        let cfg = crate::config::Config::load(&cfg_path).unwrap();
        let prod = cfg.index("products").unwrap();

        // Simulate an interrupted rebuild with both `.products.previous` and existing `.products.next`.
        let prev = data.join(".products.previous");
        let next = data.join(".products.next");
        let orig = TalonEngine::create_empty(&prev, prod.schema.clone()).unwrap();
        drop(orig);
        fs::create_dir_all(&next).unwrap();

        let bad_ndjson = next.join("pages.ndjson");
        let err_ndjson = run(&SiteOptions {
            site_dir: site.clone(),
            out_dir: None,
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: Some(bad_ndjson.display().to_string()),
            json: false,
        })
        .unwrap_err();
        assert_eq!(err_ndjson.kind(), io::ErrorKind::InvalidInput, "{err_ndjson}");
        assert!(!bad_ndjson.exists());

        let bad_out = next.join("site");
        let err_out = run(&SiteOptions {
            site_dir: site,
            out_dir: Some(bad_out.clone()),
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: None,
            json: false,
        })
        .unwrap_err();
        assert_eq!(err_out.kind(), io::ErrorKind::InvalidInput, "{err_out}");
        assert!(!bad_out.exists());

        // `Config::recover` succeeds cleanly afterward because `.products.next` was untouched.
        cfg.recover(prod).unwrap();
        assert!(cfg.dir_of(prod).join("manifest.json").exists());
        assert!(!prev.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ignored_inline_markdown_span_respects_code_spans_escapes_and_link_titles() {
        let cases = [
            "Intro <span hidden>example `</span>` draft</span> end",
            "Intro <span hidden>example \\</span> draft</span> end",
            "Intro <span hidden>example \\<\\/span> draft</span> end",
            "Intro <span hidden>see [x](/u \"</span>\") draft</span> end",
        ];
        for md in cases {
            let docs = extract_markdown(md, "/inline-skip", "skip", true);
            assert_eq!(docs.len(), 1, "md={md}");
            assert_eq!(docs[0].body, "Intro end", "md={md}");
            assert!(!docs[0].body.contains("draft"), "md={md}");
        }
    }

    #[test]
    fn unfinished_inline_html_comment_stays_literal_while_complete_and_block_comments_are_skipped()
    {
        let md = "Type <!-- to start a comment.\n\n## Install\n\nVisible.\n";
        let docs = extract_markdown(md, "/unclosed-comment", "comment", true);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].body, "Type <!-- to start a comment.");
        assert_eq!(docs[1].section, "Install");
        assert_eq!(docs[1].url, "/unclosed-comment#install");
        assert_eq!(docs[1].body, "Visible.");

        // Complete inline comments and multiline block HTML comments are still excluded.
        let complete =
            "Before <!-- secret inline --> after.\n\n<!--\nsecret block\n\nstill secret\n-->\n\nKept.\n";
        let docs2 = extract_markdown(complete, "/closed-comment", "comment", true);
        assert_eq!(docs2.len(), 1);
        assert_eq!(docs2[0].body, "Before after. Kept.");
        assert!(!docs2[0].body.contains("secret"));
    }

    #[test]
    fn multiline_html_code_block_inside_div_routes_plain_lines_to_code_and_searches_code_field() {
        let md = "<div>\n<code>\nfirst_alpha_fn()\nsecond_beta_fn()\n</code>\n</div>\n";
        let docs = extract_markdown(md, "/div-code", "div-code", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].code, "first_alpha_fn()\nsecond_beta_fn()");
        assert_eq!(docs[0].body, "");

        // End-to-end code-field search hit via `TalonEngine`.
        let root = temp_dir("div_code_search");
        let site = root.join("site");
        let out = root.join("idx");
        fs::create_dir_all(&site).unwrap();
        fs::write(site.join("page.md"), md).unwrap();
        run(&SiteOptions {
            site_dir: site,
            out_dir: Some(out.clone()),
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: None,
            json: false,
        })
        .unwrap();
        let eng = TalonEngine::open(&out).unwrap();
        let res = eng.search_parsed("@code first_alpha_fn", 10).unwrap();
        assert_eq!(res.total_hits, 1);
        drop(eng);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn skipped_html_heading_respects_markdown_code_spans_and_excludes_draft() {
        let md =
            "<div hidden>\n\n## Example `</div>` draft\n\n</div>\n\n## Visible\nPublic copy.\n";
        let docs = extract_markdown(md, "/skip-hdr", "skip-hdr", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].section, "Visible");
        assert_eq!(docs[0].url, "/skip-hdr#visible");
        assert_eq!(docs[0].body, "Public copy.");
        assert!(!docs[0].title.contains("draft"));
        assert!(!docs[0].section.contains("draft"));
        assert!(!docs[0].body.contains("draft"));
        assert!(!docs[0].code.contains("draft"));
    }

    #[test]
    fn allows_exports_under_pwa_manifest_json_and_project_schema_json() {
        let root = temp_dir("pwa_and_schema");
        let public = root.join("public");
        fs::create_dir_all(&public).unwrap();
        fs::write(
            public.join("manifest.json"),
            r#"{"name":"My Site","short_name":"Site","display":"standalone"}"#,
        )
        .unwrap();
        fs::write(public.join("index.html"), "<title>Home</title><p>Hello PWA</p>").unwrap();

        // Exporting NDJSON into a PWA `public/` directory containing a web app `manifest.json`
        // must succeed because `public/` is not a TalonSearch index directory.
        let pwa_ndjson = public.join("search.ndjson");
        run(&SiteOptions {
            site_dir: public.clone(),
            out_dir: None,
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: Some(pwa_ndjson.display().to_string()),
            json: false,
        })
        .unwrap();
        assert!(pwa_ndjson.exists());
        assert!(fs::read_to_string(&pwa_ndjson).unwrap().contains("Hello PWA"));

        // Building an index under a project directory containing an ordinary `schema.json`
        // must also succeed.
        fs::write(
            root.join("schema.json"),
            r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object"}"#,
        )
        .unwrap();
        let site_index = root.join("site-index");
        run(&SiteOptions {
            site_dir: public,
            out_dir: Some(site_index.clone()),
            base_url: None,
            exclude: vec![],
            language: StemmerMode::English,
            sections: true,
            ndjson: None,
            json: false,
        })
        .unwrap();
        assert!(talonsearch_core::is_index_dir(&site_index));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn repeated_unclosed_cdata_in_html_and_markdown_is_linear() {
        let mut html = String::with_capacity(100_000 * 9 + 64);
        html.push_str("<main>");
        for _ in 0..100_000 {
            html.push_str("<![CDATA[");
        }
        html.push_str("<p>Visible HTML</p></main>");

        let started_html = Instant::now();
        let docs_html = extract_html(&html, "/cdata.html", "cdata", true);
        assert_eq!(docs_html.len(), 1);
        assert!(docs_html[0].body.contains("Visible HTML"));
        assert!(
            started_html.elapsed() < Duration::from_secs(2),
            "100k unclosed HTML CDATA took {:?}",
            started_html.elapsed()
        );

        let mut md = String::with_capacity(100_000 * 9 + 40);
        md.push_str("Intro ");
        for _ in 0..100_000 {
            md.push_str("<![CDATA[");
        }
        md.push_str("\n\nVisible MD\n");

        let started_md = Instant::now();
        let docs_md = extract_markdown(&md, "/cdata", "cdata", true);
        assert_eq!(docs_md.len(), 1);
        assert!(docs_md[0].body.contains("Visible MD"));
        assert!(
            started_md.elapsed() < Duration::from_secs(2),
            "100k unclosed Markdown CDATA took {:?}",
            started_md.elapsed()
        );
    }

    #[test]
    fn repeated_tags_in_quotes_of_a_tag_without_an_end_are_linear() {
        let html = format!("<main><p>Visible</p><a{}", "=\"<a\"".repeat(100_000));
        let started = Instant::now();
        let docs = extract_html(&html, "/quotes.html", "quotes", true);
        assert!(docs[0].body.contains("Visible"));
        let md = format!("Visible <a{}<", " x=\"<a \"".repeat(100_000));
        let docs = extract_markdown(&md, "/quotes", "quotes", true);
        assert!(docs[0].body.contains("Visible"));
        assert!(started.elapsed() < Duration::from_secs(4), "took {:?}", started.elapsed());
    }

    #[test]
    fn repeated_incomplete_md_open_tags_are_linear() {
        let mut md = String::with_capacity(100_000 * 2 + 32);
        for _ in 0..100_000 {
            md.push_str("<a");
        }
        md.push_str(" visible\n");

        let started = Instant::now();
        let docs = extract_markdown(&md, "/lt-a", "lt-a", true);
        assert_eq!(docs.len(), 1);
        assert!(docs[0].body.ends_with("visible"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "100k repeated `<a` took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn inline_tail_index_skips_paragraphs_without_link_open_and_stays_sparse() {
        let mut no_link = "a".repeat(4 * 1024 * 1024);
        no_link.push_str("()");
        assert!(
            InlineTailIndex::try_build(no_link.as_bytes()).is_none(),
            "paragraphs without `](` must not build an InlineTailIndex"
        );
        let docs = extract_markdown(&no_link, "/large-parens", "large", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].body.len(), no_link.len());

        let mut single_link = "a".repeat(4 * 1024 * 1024);
        single_link.push_str(" [guide](/docs/install) tail");
        let idx = InlineTailIndex::try_build(single_link.as_bytes())
            .expect("single inline link should build a sparse InlineTailIndex");
        assert_eq!(idx.candidates.len(), 1);
        assert_eq!(idx.bare_dest_end.len(), 1);
    }

    #[test]
    fn multiline_pi_declaration_and_cdata_html_blocks_do_not_parse_inner_tags() {
        let pi_md = "<?build\n<script>\n?>\n## Install\nRun setup\n";
        let docs_pi = extract_markdown(pi_md, "/pi", "pi", true);
        assert_eq!(docs_pi.len(), 1);
        assert_eq!(docs_pi[0].section, "Install");
        assert_eq!(docs_pi[0].url, "/pi#install");
        assert_eq!(docs_pi[0].body, "Run setup");

        let pi_trailing = "<?build\n<script>\n?> After PI\n\n## Install\nRun setup\n";
        let docs_pi_trailing = extract_markdown(pi_trailing, "/pi-after", "pi", true);
        assert_eq!(docs_pi_trailing.len(), 2);
        assert_eq!(docs_pi_trailing[0].body, "After PI");
        assert_eq!(docs_pi_trailing[1].section, "Install");
        assert_eq!(docs_pi_trailing[1].body, "Run setup");

        let decl_md = "<!DOCTYPE\n<script>\n>\n## Install\nRun setup\n";
        let docs_decl = extract_markdown(decl_md, "/decl", "decl", true);
        assert_eq!(docs_decl.len(), 1);
        assert_eq!(docs_decl[0].section, "Install");
        assert_eq!(docs_decl[0].url, "/decl#install");
        assert_eq!(docs_decl[0].body, "Run setup");

        let decl_clean = "<!DOCTYPE\n  html\n>\n## Install\nRun setup\n";
        let docs_decl_clean = extract_markdown(decl_clean, "/decl2", "decl", true);
        assert_eq!(docs_decl_clean.len(), 1);
        assert_eq!(docs_decl_clean[0].section, "Install");
        assert_eq!(docs_decl_clean[0].body, "Run setup");

        let cdata_md = "<![CDATA[\n<script>\n]]>\n## Install\nRun setup\n";
        let docs_cdata = extract_markdown(cdata_md, "/cdata-block", "cdata", true);
        assert_eq!(docs_cdata.len(), 1);
        assert_eq!(docs_cdata[0].section, "Install");
        assert_eq!(docs_cdata[0].url, "/cdata-block#install");
        assert_eq!(docs_cdata[0].body, "Run setup");
    }

    #[test]
    fn repeated_balanced_bare_link_destinations_are_linear() {
        for pat in ["[b](((x))", "[b]((x))"] {
            let mut md = String::with_capacity(100_000 * pat.len() + 16);
            md.push_str("[a](");
            for _ in 0..100_000 {
                md.push_str(pat);
            }
            md.push_str(" tail\n");

            let started = Instant::now();
            let docs = extract_markdown(&md, "/bare-dest", "bare", true);
            assert_eq!(docs.len(), 1, "pat={pat}");
            assert!(docs[0].body.contains("tail"), "pat={pat}");
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "100k repeated bare link destinations ({pat}) took {:?}",
                started.elapsed()
            );
        }
    }

    #[test]
    fn wrapped_quoted_yaml_frontmatter_over_50k_lines_is_linear() {
        let mut md = String::with_capacity(50_000 * 4 + 64);
        md.push_str("---\ntitle: \"start\n");
        for _ in 0..50_000 {
            md.push_str("  w\n");
        }
        md.push_str("  end\"\n---\nBody copy.\n");

        let started = Instant::now();
        let docs = extract_markdown(&md, "/yaml-scale", "fallback", true);
        assert_eq!(docs.len(), 1);
        assert!(docs[0].title.starts_with("start w w"));
        assert_eq!(docs[0].body, "Body copy.");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "50k-line wrapped YAML scalar took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn type1_html_blocks_close_with_whitespace_before_gt() {
        let md_script = "<script>const x = 1;</script >\n## Heading\nBody text.\n";
        let docs_script = extract_markdown(md_script, "/t1-script", "t1", true);
        assert_eq!(docs_script.len(), 1);
        assert_eq!(docs_script[0].section, "Heading");
        assert_eq!(docs_script[0].url, "/t1-script#heading");
        assert_eq!(docs_script[0].body, "Body text.");

        let md_pre = "<pre>x</pre >\n## Heading\nBody text.\n";
        let docs_pre = extract_markdown(md_pre, "/t1-pre", "t1", true);
        assert_eq!(docs_pre.len(), 2);
        assert_eq!(docs_pre[0].code, "x");
        assert_eq!(docs_pre[1].section, "Heading");
        assert_eq!(docs_pre[1].url, "/t1-pre#heading");
        assert_eq!(docs_pre[1].body, "Body text.");
    }

    #[test]
    fn unfinished_pending_tag_at_end_of_non_blank_html_block_never_drops_following_fence() {
        let md = "<script>x</script><span\n```sh\nrun\n```\n";
        let docs = extract_markdown(md, "/html-pend", "pend", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].body, "<span");
        assert_eq!(docs[0].code, "run");
    }

    #[test]
    fn unmatched_container_end_tags_in_skipped_subtree_are_linear_in_html_and_markdown() {
        let count = 100_000usize;
        let mut inner = String::with_capacity(count * 9 + 64);
        inner.push_str("<li data-pagefind-ignore>");
        for _ in 0..count {
            inner.push_str("<ul>");
        }
        for _ in 0..count {
            inner.push_str("</ol>");
        }
        inner.push_str("draft</li>");

        let html = format!("<main><p>Visible HTML</p><ul>{inner}</ul></main>");
        let started_html = Instant::now();
        let docs_html = extract_html(&html, "/skip-linear.html", "skip", true);
        assert_eq!(docs_html.len(), 1);
        assert_eq!(docs_html[0].body, "Visible HTML");
        assert!(
            started_html.elapsed() < Duration::from_secs(2),
            "100k nested <ul> + 100k </ol> in HTML took {:?}",
            started_html.elapsed()
        );

        let md = format!("Visible MD\n\n<ul>{inner}</ul>\n");
        let started_md = Instant::now();
        let docs_md = extract_markdown(&md, "/skip-linear", "skip", true);
        assert_eq!(docs_md.len(), 1);
        assert_eq!(docs_md[0].body, "Visible MD");
        assert!(
            started_md.elapsed() < Duration::from_secs(2),
            "100k nested <ul> + 100k </ol> in Markdown took {:?}",
            started_md.elapsed()
        );

        // Matching an outer `<ol>` unwinds all inner `<ul>` entries and updates per-kind counts
        // so subsequent unmatched `</ul>` tags stay O(1) and the sibling `<li>` is indexed.
        let mut unwind = String::with_capacity(count * 4 + 128);
        unwind.push_str("<main><ul><li data-pagefind-ignore><ol>");
        for _ in 0..count {
            unwind.push_str("<ul>");
        }
        unwind.push_str("draft</ol>");
        for _ in 0..1000 {
            unwind.push_str("</ul>");
        }
        unwind.push_str("<li>After Unwind</li></ul></main>");
        let docs_unwind = extract_html(&unwind, "/skip-unwind.html", "skip", true);
        assert_eq!(docs_unwind.len(), 1);
        assert_eq!(docs_unwind[0].body, "After Unwind");
    }

    #[test]
    fn direct_doc_input_matches_mapper_read_doc_across_all_field_combinations() {
        let dir = temp_dir("direct_doc_input");
        let eng = TalonEngine::create_empty(&dir, site_schema(StemmerMode::English)).unwrap();
        let mapper = eng.mapper();

        let cases = [
            SiteDoc {
                id: "/docs/guide#setup".to_owned(),
                title: SharedStr::new("Install & \"Setup\" \\ Path"),
                section: "Step 1\tNext\nLine".to_owned(),
                code: "cargo build --release\n".to_owned(),
                body: "Body text with quotes \" and backslash \\ and emoji 🚀".to_owned(),
                url: "/docs/guide#setup".to_owned(),
                page_url: SharedStr::new("/docs/guide"),
            },
            SiteDoc {
                id: "/empty-code-and-body".to_owned(),
                title: SharedStr::new("Title Only"),
                section: String::new(),
                code: String::new(),
                body: String::new(),
                url: "/empty-code-and-body".to_owned(),
                page_url: SharedStr::new("/empty-code-and-body"),
            },
            SiteDoc {
                id: "/section-only".to_owned(),
                title: SharedStr::new(""),
                section: "Only Section".to_owned(),
                code: "let x = 1;".to_owned(),
                body: String::new(),
                url: "/section-only".to_owned(),
                page_url: SharedStr::new("/section-only"),
            },
            SiteDoc {
                id: "/ctrl-chars".to_owned(),
                title: SharedStr::new("a\x00b\x08c\x0cd\x1fe"),
                section: "s\r\n\t\"\\".to_owned(),
                code: String::new(),
                body: "non-empty body".to_owned(),
                url: "/ctrl-chars".to_owned(),
                page_url: SharedStr::new("/ctrl-chars"),
            },
            SiteDoc {
                id: "/max-url".to_owned(),
                title: SharedStr::new("Max"),
                section: String::new(),
                code: String::new(),
                body: "ok".to_owned(),
                url: "a".repeat(MAX_TEXT_VALUE_BYTES),
                page_url: SharedStr::new(&"b".repeat(MAX_TEXT_VALUE_BYTES)),
            },
        ];

        for doc in cases {
            let mut map = Map::with_capacity(7);
            map.insert("id".to_owned(), Value::String(doc.id.clone()));
            map.insert("title".to_owned(), Value::String(doc.title.as_str().to_owned()));
            map.insert("section".to_owned(), Value::String(doc.section.clone()));
            map.insert("code".to_owned(), Value::String(doc.code.clone()));
            map.insert("body".to_owned(), Value::String(doc.body.clone()));
            map.insert("url".to_owned(), Value::String(doc.url.clone()));
            map.insert("page_url".to_owned(), Value::String(doc.page_url.as_str().to_owned()));
            let via_mapper = mapper.read_doc(&map).unwrap();
            let direct = site_doc_to_input(mapper, doc).unwrap();
            assert_eq!(direct, via_mapper);
        }

        // Oversized filter URL and empty/oversized IDs are rejected just like `mapper.read_doc`.
        let bad_url = SiteDoc {
            id: "/bad-url".to_owned(),
            title: SharedStr::new("T"),
            section: String::new(),
            code: String::new(),
            body: "b".to_owned(),
            url: "x".repeat(MAX_TEXT_VALUE_BYTES + 1),
            page_url: SharedStr::new("/ok"),
        };
        assert!(site_doc_to_input(mapper, bad_url).is_err());

        let bad_id = SiteDoc {
            id: String::new(),
            title: SharedStr::new("T"),
            section: String::new(),
            code: String::new(),
            body: "b".to_owned(),
            url: "/ok".to_owned(),
            page_url: SharedStr::new("/ok"),
        };
        assert!(site_doc_to_input(mapper, bad_id).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_wave_extraction_matches_sequential_bit_for_bit() {
        let dir = temp_dir("parallel_equiv");
        for i in 0..24usize {
            let html = format!(
                "<!doctype html><html><head><title>HTML {i} &amp; More</title>\
                 <meta name=\"description\" content=\"Desc {i}\"></head>\
                 <body><nav>Skip</nav><main><h1>HTML {i}</h1><p>Intro {i}.</p>\
                 <h2 id=\"s1\">Sec 1</h2><p>Body {i}</p><pre><code>code_{i}</code></pre>\
                 </main></body></html>"
            );
            fs::write(dir.join(format!("page-{i:02}.html")), html).unwrap();

            let md = format!(
                "---\ntitle: \"MD {i}\"\ndescription: Md desc {i}\n---\n\n\
                 Intro **bold** [link](/x/{i}) and `inline_{i}`.\n\n\
                 ## Section A\n\nPlain prose without triggers {i}.\n\n\
                 ```rust\nlet v = {i};\n```\n"
            );
            fs::write(dir.join(format!("doc-{i:02}.md")), md).unwrap();
        }
        // Include an oversized file to confirm deterministic skip accounting.
        fs::write(dir.join("too-big.md"), "x".repeat(4096)).unwrap();

        let mut seq_docs = Vec::new();
        let seq_stats =
            stream_site_docs_inner(&dir, Some("/docs"), &[], true, 2048, false, |doc| {
                seq_docs.push(doc);
                Ok(())
            })
            .unwrap();

        let mut par_docs = Vec::new();
        let par_stats = stream_site_docs_inner(&dir, Some("/docs"), &[], true, 2048, true, |doc| {
            par_docs.push(doc);
            Ok(())
        })
        .unwrap();

        assert_eq!(par_stats.pages, seq_stats.pages);
        assert_eq!(par_stats.documents, seq_stats.documents);
        assert_eq!(par_stats.skipped_large, seq_stats.skipped_large);
        assert_eq!(par_stats.pages, 48);
        assert_eq!(par_stats.skipped_large, 1);
        assert_eq!(par_docs, seq_docs);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn inline_markdown_fast_path_borrows_plain_text_and_handles_utf8_edge_cases() {
        let empty = FxHashSet::default();
        let plain = "Plain UTF-8 prose café 日本語 without markdown triggers.";
        assert!(
            matches!(strip_inline_markdown_with_refs(plain, &empty), Cow::Borrowed(s) if s == plain)
        );

        // Backslash before multi-byte UTF-8 and split HTML entity across delimiters.
        assert_eq!(strip_inline_markdown(r"\é and &am**p**;"), r"\é and &");
        // Unicode punctuation flanking around emphasis delimiters vs intraword `_`.
        assert_eq!(
            strip_inline_markdown("「**強調**」と「_斜体_」と~~取消~~"),
            "「強調」と「斜体」と取消"
        );
        assert_eq!(strip_inline_markdown("と_斜体_と"), "と_斜体_と");
        assert_eq!(strip_inline_markdown("foo__bar and 2 * 3"), "foo__bar and 2 * 3");

        // Trailing backslashes across every Pass-1 / Pass-2 trigger combination must terminate
        // cleanly and preserve the literal trailing `\`.
        assert_eq!(strip_inline_markdown(r"`x`\"), r"x\");
        assert_eq!(strip_inline_markdown(r"[a](/u)\"), r"a\");
        assert_eq!(strip_inline_markdown(r"[a](/u) `x`\"), r"a x\");
        assert_eq!(strip_inline_markdown(r"**bold**\"), r"bold\");
        assert_eq!(strip_inline_markdown(r"_em_\"), r"em\");
        assert_eq!(strip_inline_markdown(r"~~strike~~\"), r"strike\");
        assert_eq!(strip_inline_markdown(r"&amp;\"), r"&\");
        assert_eq!(strip_inline_markdown(r"\"), r"\");
        let md_trailing = extract_markdown("`x`\\\n\n<p>hi</p>\\\n", "/trail", "trail", true);
        assert_eq!(md_trailing.len(), 1);
        assert_eq!(md_trailing[0].body, r"x\ hi \");
    }

    #[test]
    fn ndjson_fast_serializer_matches_serde_json_bit_for_bit() {
        let doc = SiteDoc {
            id: "/guide/\"quotes\"\\slash".to_owned(),
            title: SharedStr::new("Title \x00\x08\x0c\n\r\t\x1f & café 🚀"),
            section: "Sec \"A\"".to_owned(),
            code: "let s = \"hi\\n\";".to_owned(),
            body: "Line 1\tLine 2".to_owned(),
            url: "/guide#a".to_owned(),
            page_url: SharedStr::new("/guide"),
        };
        let mut expected = serde_json::to_vec(&doc).unwrap();
        expected.push(b'\n');
        let mut actual = Vec::new();
        write_site_doc_ndjson_line(&mut actual, &doc);
        assert_eq!(actual, expected);
    }

    #[test]
    fn reference_label_lookup_matches_greek_final_sigma_definition_normalization() {
        // `str::to_lowercase()` maps word-final capital sigma `Σ` in `"ΑΣ"` to final sigma `ς`
        // (`"ας"`), whereas per-char `char::to_lowercase()` yields `"ασ"`. Both definition
        // normalization and lookup normalization must agree.
        let mut buf = String::new();
        normalize_link_label_into("  ΑΣ  ", &mut buf);
        assert_eq!(buf, normalize_link_label("  ΑΣ  "));
        assert_eq!(buf, "ας");

        let md = "See [text][ΑΣ], [ΑΣ][], and [ΑΣ].\n\n[ΑΣ]: /greek-sigma\n";
        let docs = extract_markdown(md, "/sigma", "sigma", true);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].body, "See text, ΑΣ, and ΑΣ.");

        // Also confirm `MdHtmlFilter`'s protected reference-link tail check matches `[ΑΣ]`.
        let md_html_ref = "Keep [label][<script>ΑΣ] literal.\n\n[<script>ΑΣ]: /url\n";
        let docs_html = extract_markdown(md_html_ref, "/sigma-html", "sigma", true);
        assert_eq!(docs_html.len(), 1);
        assert_eq!(docs_html[0].body, "Keep label literal.");
    }

    #[test]
    fn parallel_waves_respect_byte_cap_and_stream_section_dense_files_identically() {
        use std::fmt::Write as _;

        // Greedy wave planner caps by both file count and cumulative raw bytes, while always
        // advancing by at least one file even when an individual file exceeds `max_bytes`.
        let sizes = [100, 100, 100, 250, 500, 50, 50];
        let mut waves = Vec::new();
        let mut start = 0usize;
        while start < sizes.len() {
            let end = next_wave_end(&sizes, start, 4, 250);
            assert!(end > start);
            waves.push(start..end);
            start = end;
        }
        assert_eq!(waves, vec![0..2, 2..3, 3..4, 4..5, 5..7]);

        // Verify dense-heading pages that trip the per-file extracted-doc budget (`> 2 MiB`)
        // fall back cleanly to sequential streaming and match sequential extraction bit-for-bit.
        let dir = temp_dir("parallel_dense_cap");
        let long_base = format!("/{}", "segment/".repeat(250));
        assert!(long_base.len() > 2_000);

        let mut dense_md = String::from("# Dense\n\n");
        for s in 0..1_200usize {
            let _ = write!(dense_md, "## S{s}\n\nB{s}\n\n");
        }
        assert!(dense_md.len() < PARALLEL_INLINE_FILE_BYTES as usize);
        // 1,200 sections * >2,000-byte `url` exceeds `PARALLEL_MAX_FILE_DOCS_BYTES` (2 MiB).
        for i in 0..18usize {
            if i % 6 == 0 {
                fs::write(dir.join(format!("p{i:02}.md")), &dense_md).unwrap();
            } else {
                fs::write(dir.join(format!("p{i:02}.md")), format!("# Page {i}\n\nHello {i}.\n"))
                    .unwrap();
            }
        }

        let mut seq_docs = Vec::new();
        let seq_stats =
            stream_site_docs_inner(&dir, Some(&long_base), &[], true, MAX_FILE_BYTES, false, |d| {
                seq_docs.push(d);
                Ok(())
            })
            .unwrap();

        let mut par_docs = Vec::new();
        let par_stats =
            stream_site_docs_inner(&dir, Some(&long_base), &[], true, MAX_FILE_BYTES, true, |d| {
                par_docs.push(d);
                Ok(())
            })
            .unwrap();

        assert_eq!(par_stats.pages, seq_stats.pages);
        assert_eq!(par_stats.documents, seq_stats.documents);
        assert_eq!(par_stats.skipped_large, seq_stats.skipped_large);
        assert_eq!(par_docs, seq_docs);
        let _ = fs::remove_dir_all(&dir);
    }
}

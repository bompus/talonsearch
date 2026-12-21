# Changelog

All notable changes to TalonSearch are documented in this file.

## 0.1.0 - 2026-12-20

### Added

- `talonsearch-core`: Segment Format v2.1 with varint-delta `BlockHeader` (exact `has_title` and `has_title_code` flags), adaptive PFOR-BP128 postings and bit-flipped mixed TFs, inline pulsed `df == 1` singletons, 6-bit quantized BM25F scoring, zero-Zstd PFOR-BP128 unshifted body positions with `all_single` tags and adaptive sparse/bitmap multiplicity, columnar Zstd level-9 dictionary-trained 16-doc docstore blocks (`u32` `docstore.idx` v2), Zstd-compressed `roaring.bin` with O(1) year range bitmaps, streaming Zstd `dict.zst` and lazy delta-varint `infix.zst` (open-fd safe across compaction), monotonic-accelerated `docids.bin`, CRC32-framed `l0.wal` with torn-tail truncation, internal-ID `RoaringBitmap` tombstones, and atomic `ArcSwap` compaction.
- Per-index `IndexSchema` (`stemmer`: `english` or `none`, configurable `min_infix_len`, field weights, title-weighted proximity boost with packed-TF upper-bound pruning, and query-time synonyms).
- Hybrid single-writer / multi-reader live synchronization via 64-byte `state.shm` atomic generation and WAL offset tracking (`open_read_only_live`).
- `talonsearchd`: standalone multi-index HTTP/1.1 daemon (`mimalloc` with post-build/compaction arena purging) over TCP and Unix domain sockets (`--http`, `--http-unix`, `--cors-origin`), serving `/health`, `/indexes`, `/indexes/:name`, `/indexes/:name/stats`, `GET|POST /indexes/:name/search`, `/indexes/:name/documents`, and `/indexes/:name/compact`.
- `talonsearch-ffi`: C-ABI shared library (`libtalonsearch_ffi`) with zero-JSON binary fast path (`talon_search_fast`) and thread-local `talon_last_error()`.
- `talonsearch-pg-cdc`: pure-Rust PostgreSQL `pgoutput` logical-replication CDC streamer with `SCRAM-SHA-256`, `rustls` TLS, snapshot-consistent `COPY` backfill, per-transaction batching, `UnchangedToast` column preservation, and atomic `lsn.checkpoint` resume.
- `packages/talonsearch`: zero-dependency compiled ESM TypeScript package (`talonsearch` universal HTTP/UDS client, `talonsearch/handler` Fetch + Node.js HTTP handlers with server-enforced `authorize` ACL hook, and `talonsearch/native` Bun FFI client with 5-platform `@talonsearch/*` precompiled binaries).
- `conformance/` parity test suite, `bench/` benchmark/chart/drift gate pipeline, `llms.txt`, and pinned-SHA GitHub Actions CI and publish workflows.

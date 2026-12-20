# Changelog

All notable changes to TalonSearch are documented in this file.

## Unreleased

### Added

- `talonsearch-core`: immutable memory-mapped search segments with SIMD-BP128 postings, inline pulsed singletons (`df == 1`), 8-bit LUT BM25F scoring, zstd level-3 dictionary-trained 128-doc position blocks, zstd level-9 dictionary-trained 16-doc docstore blocks, WiredTiger-inspired 32-key front-coded term/surface dictionaries, delta-bitpacked `docids.bin`, Roaring bitmap ACL filters and facets, CRC32-framed `l0.wal` crash recovery, and atomic `ArcSwap` segment compaction.
- Per-index `IndexSchema` configuration (`stemmer`: `english` or `none`, configurable `min_infix_len`, configurable field weights, title-weighted proximity boost, and query-time synonyms).
- Hybrid single-writer / multi-reader live synchronization via `state.shm` atomic generation + WAL offset tracking (`open_read_only_live`).
- `talonsearchd`: standalone daemon supporting HTTP/1.1 + Unix Domain Socket (`--unix`) REST/NDJSON endpoints and persistent low-latency line-framed IPC (`--ipc-port` / `--ipc-unix`).
- `talonsearch-ffi`: C-ABI shared library (`libtalonsearch`) for zero-IPC embedded and `read_only_live` shared-index access.
- `talonsearch-pg-cdc`: PostgreSQL `pgoutput` logical-replication binary protocol decoder, table-to-index mapper, and LSN-checkpointed streaming sync connector.
- `packages/talonsearch`: zero-dependency TypeScript client supporting `fetch` (HTTP & Unix socket), `bun:ffi` native embedded / live-reader mode, persistent TCP/UDS IPC, and an Elysia plugin helper.
- `conformance/` parity test suite, `bench/` 4-entrypoint benchmark/chart/drift pipeline, and pinned-SHA GitHub Actions CI & publish workflows.

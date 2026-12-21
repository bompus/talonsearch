# Changelog

All notable changes to TalonSearch are documented in this file.

## 0.1.0 - 2026-12-21

Initial release.

### Added

- Core Rust search engine (`talonsearch-core`) with BM25F ranking, index- and query-time field weights, title-weighted proximity, exact and slop phrases, prefix/infix/fuzzy matching, boolean exclusion, single-field scopes, Roaring IN/NOT-IN ACL filters, custom sorting, facets, customizable snippets, score explanations, 18 Snowball stemmers, synonyms, pagination (`offset`, `include_docs`), lazy block-indexed dictionary opens, single-writer locking, auto-flush, tiered compaction, and durable WAL updates.
- Shared-memory live reader mode (`open_read_only_live`) for zero-IPC reads alongside a single writer.
- Multi-index HTTP/1.1 daemon (`talonsearchd`) over TCP and Unix sockets with search, parallel `/msearch` batching, bulk segment ingest, batch document fetch/delete, flush, compaction, and index stats.
- Native C-ABI and zero-dependency Node-API library (`talonsearch-ffi`) serving both Bun (`bun:ffi`) and Node.js (`process.dlopen`) from one shared binary.
- Pure-Rust PostgreSQL `pgoutput` logical-replication CDC streamer (`talonsearch-pg-cdc`) with `SCRAM-SHA-256`, TLS, streaming `COPY` backfill, per-table index isolation, soft-delete/filter rules, failover slots, and durable LSN checkpoint resume.
- Pure-Rust MySQL and MariaDB Binlog v4 row-based CDC streamer (`talonsearch-mysql-cdc`) with `mysql_native_password`/`caching_sha2_password`, TLS, `INFORMATION_SCHEMA` introspection, consistent-snapshot backfill, per-table index isolation, soft-delete rules, and durable binlog checkpoint resume.
- Zero-dependency loadable SQLite virtual-table extension (`talonsearch-sqlite`) supporting `USING talonsearch(...)`, `MATCH`, BM25F scoring, snippets, pushed-down filters, transactional writes, and `ro_live` shared-memory sync.
- Zero-dependency TypeScript package (`talonsearch`, `talonsearch/handler`, `talonsearch/native` with a static `"bun"` export condition for Bun AOT `--compile --trim`) with typed `TalonHttpError` and Fetch/Node framework handlers.
- Zero-dependency PHP (`ext-ffi` + `ext-curl` TCP/UDS), Python (`ctypes` + stdlib TCP/UDS), and Go (pure-Go TCP/UDS + runtime-loaded `NativeIndex` FFI) client libraries.

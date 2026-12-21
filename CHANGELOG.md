# Changelog

All notable changes to TalonSearch are documented in this file.

## 0.1.0 - 2026-12-20

Initial release.

### Added

- Core Rust search engine (`talonsearch-core`) with tiered multi-segment LSM storage, index-time DocID clustering, BM25F ranking with title-weighted proximity, exact phrases, infix substrings, fuzzy matching, Roaring ACL filters, facets, snippets, synonyms, and crash-safe WAL updates.
- Shared-memory live reader mode (`open_read_only_live`) for zero-IPC reads alongside a single writer.
- Multi-index HTTP/1.1 daemon (`talonsearchd`) over TCP and Unix sockets with search, `/msearch` batching, document CRUD, flush, compaction, and index stats.
- Native C-ABI + zero-dependency Node-API library (`talonsearch-ffi`) serving both Bun (`bun:ffi`) and Node.js (`process.dlopen`) from one shared binary.
- Pure-Rust PostgreSQL `pgoutput` logical-replication CDC streamer (`talonsearch-pg-cdc`) with `SCRAM-SHA-256`, TLS (`--sslrootcert`, `no-verify`), direct streaming `COPY` backfill, `--url`/`DATABASE_URL`, and `lsn.checkpoint` resume.
- Zero-dependency TypeScript package (`talonsearch`, `talonsearch/handler`, `talonsearch/native`) with typed `TalonHttpError` and Fetch/Node framework handlers.

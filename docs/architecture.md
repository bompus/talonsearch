# TalonSearch Architecture & Storage Layout

This document describes TalonSearch's workspace layout, on-disk `segment-v2.2` / `dict.zst` format, and query execution internals. For usage and APIs, see the [documentation](README.md).

## Workspace layout

| Path                            | Role                                                                                                         |
| ------------------------------- | ------------------------------------------------------------------------------------------------------------ |
| `crates/talonsearch-core`       | Core Rust engine: analyzer, BM25F/BMW query engine, segment v2.2 codec, WAL, `state.shm`                     |
| `crates/talonsearchd`           | Multi-index HTTP/1.1 daemon (TCP + Unix socket, `epoll`/`poll` idle keep-alive pool)                         |
| `crates/talonsearch-ffi`        | Shared library (`libtalonsearch_ffi`) exporting both C-ABI and zero-dep Node-API                             |
| `crates/talonsearch-sqlite`     | Zero-dep loadable SQLite virtual-table extension (`USING talonsearch(...)`)                                  |
| `crates/talonsearch-cdc-common` | Shared row-to-document mapping, TLS, URL parser, checkpoint writer, engine bootstrap                         |
| `crates/talonsearch-cli`        | The `talonsearch` command: `talonsearch.json`, imports, database sources, and `serve`                        |
| `crates/talonsearch-pg-cdc`     | Pure-Rust PostgreSQL `pgoutput` logical-replication CDC streamer                                             |
| `crates/talonsearch-mysql-cdc`  | Pure-Rust MySQL / MariaDB Binlog v4 row-based CDC streamer                                                   |
| `native/bun-zstd`               | Builds Bun's zstd, which packs stored documents in the release builds for Linux x86-64                       |
| `packages/talonsearch`          | Zero-dep TypeScript SDK (`talonsearch`, `talonsearch/handler`, `talonsearch/native` + static `"bun"` export) |
| `packages/php`                  | Zero-dep PHP client (`ext-curl` TCP/UDS + `ext-ffi` native)                                                  |
| `packages/python`               | Zero-dep Python client (`http.client` TCP/UDS + `ctypes` native)                                             |
| `packages/go`                   | Zero-dep Go client (`net/http` TCP/UDS + runtime-loaded `TalonNativeIndex` FFI)                              |
| `conformance`                   | Cross-transport parity and feature conformance tests                                                         |
| `bench`                         | Protocol v2 corpus generator, 200K repo bench, 200K–10M scaling sweep, chart generator                       |

## On-disk segment format (`segment-v2.2`)

Each immutable segment directory holds mmap-backed files read without copying into heap memory until touched:

- **`dict.zst`:** Uncompressed chunk-first-key directory followed by independent Zstd-compressed chunks of 1,024 front-coded stems, 16-byte packed `TermMeta` (`df`, posting/position offsets, `max_q6`, inline `df == 1` singleton pulsing), per-term max field TFs, and a separate lazy Zstd frame for `title_metas`. Opening a segment is `O(1)` (`0` chunks decompressed on cold open; single-query CLI opens decode only the touched 1,024-term chunk).
- **`postings.bin` & `title_postings.bin`:** 128-doc blocks with varint-delta block headers, adaptive PFOR-BP128 doc deltas and flipped mixed TFs with SIMD prefix-sum decoding, and stride-32 skip tables storing per-stride `max_qtf` and title/code bitmasks. Documents are clustered at build time by `(tenant_id, status, year DESC, id)` so common multi-tenant ACL filters collapse to contiguous doc-ID ranges.
- **`positions.bin` & `title_positions.bin`:** Zero-Zstd adaptive PFOR-BP128 unshifted positions with all-single-position and sparse/bitmap tags for fast phrase and proximity checks.
- **`docids.bin`:** `O(1)` internal-to-external ID lookup: nothing per document when IDs are consecutive, 4 bytes when their range fits in 32 bits, 8 bytes otherwise. When documents are not stored in ID order, a sorted ID permutation (4 bytes per document) follows in the same file, for `O(log N)` point lookups (`getDoc`, updates, deletes) through mmap, without loading into heap RAM.
- **`docstore.bin`, `docstore.idx`, `docstore.dict`:** Columnar Zstd level-9 docstore (Bun's zstd or the C one, see `native/bun-zstd`; the format is the same) in configurable `4 | 8 | 16`-doc blocks (default `8`) with a dictionary per segment (`docstore.dict`, loaded lazily on first doc fetch/snippet; learned from 96 blocks; a segment of up to 65,536 documents, unless it comes from a merge, takes over one that an older segment has learned from that many, by a hard link) and zero-alloc mmap block index (`docstore.idx`). Blocks with string IDs or stored fields append two columns, `key` and `extra` (a JSON object); other indexes are byte-identical to before.
- **`roaring.bin`:** Zstd-compressed Roaring bitmaps for `tenant_id`, `status`, `category`, and `year`, mmap'd and decoded lazily on first filtered, faceted, or year-sorted query. Filters that are not a contiguous range of the clustering order use them, cached, during the search; pure exclusions join the segment's tombstones.
- **`infix.zst`:** The spellings, front-coded in blocks of 32 and packed in parts of 8 blocks, for prefix, infix and fuzzy queries. A query unpacks only the parts with blocks that can match. Two small lists say so: how the words of each block start and how long they are, and which blocks contain each 3-byte gram (once for all words, and once for those in a title or code if they are fewer than half).
- **`sums.bin`:** A CRC-32 for every 16 KiB of each other file, and in `docstore.bin` for every block, and an XXH64 of each whole file. Each part is compared once, when a request first needs it, so opening an index stays fast. Indexes of earlier versions have none; they get it with the next merge or `compact`.

## Write path, LSM tiers, and `state.shm`

- **Field mapping:** `mapping.rs` is the one translator between a caller's names and the engine's. HTTP, the C ABI, the command and database sync all use it. A string ID is stored under its XXH64 hash with the original kept beside it, and a write whose hash belongs to a different ID is refused.
- **Choosing a path:** batches of 4,096 or more documents become a segment directly; smaller ones go through the WAL. Segments merge once 12 have built up.
- **Sync:** the engine records the IDs a sync sends, plus any others written meanwhile, and deletes the rest on commit.

- **Single-writer OS lock:** Opening a writable `TalonEngine` acquires an exclusive non-blocking flock on `writer.lock`.
- **Live L0 WAL + auto-flush:** Writes append to `l0.wal` and update the in-memory `L0Memtable` (immediately searchable with global cross-segment IDF and proximity parity). At `32,768` docs or `32 MiB` of WAL, a background thread moves L0 to a new immutable sorted segment, and another merges small segments. Writes and searches go on meanwhile: new documents go into an empty table beside the one being moved, and searches read both. Writes wait only when L0 reaches eight times those limits. `sync_wal` waits for the disk without holding up writes or searches, and callers that arrive together share one disk sync.
- **Tiered wave-bounded compaction:** Compaction merges tail segments first and caps output segments to `400,000`-doc / `256 MiB` waves with copy-on-write delta tombstones.
- **Copies on other servers:** a copy fetches finished files, checks them against the leader's checksums, and appends the bytes of the leader's log to its own. Live readers open its directory like any other. Segments and generations have their own numbers there, and its log is named after the generation (`l0_7.wal`), so that one rename of `manifest.json` replaces segments, deletions and log together. A leader keeps replaced files while a copy fetches them ([limits](several-servers.md)). A copy and its leader need the same `COPY_FORMAT`, which rises with the index format.
- **Zero-IPC live readers (`state.shm`):** A 64-byte shared-memory header exposes the writer's manifest generation and live WAL byte offset so co-located `openReadOnlyLive` readers (TypeScript, Python, PHP, Go, SQLite, or `talonsearchd --read-only-live`) tail new WAL frames and reload flushes/compactions atomically with zero sockets.

## Disk & memory profile

- **Disk (`34.59 MiB` for 200,000 benchmark documents):** `positions.bin` `11.64 MiB`, `postings.bin` `11.45 MiB`, `docstore.bin` `6.06 MiB` (`+ 134 KB` idx/dict), `title_postings.bin` `1.70 MiB` + `title_positions.bin` `0.86 MiB`, `docids.bin` `1.53 MiB`, `dict.zst` `0.54 MiB`, `roaring.bin` `0.12 MiB`, `infix.zst` `0.56 MiB`.
- **Server memory (`talonsearchd`):** 27 MiB at 1,000,000 benchmark documents and 204 MiB across 24 segments at 10,000,000, after queries, with `epoll`/`poll` idle keep-alive multiplexing holding up to 10,000 concurrent idle sockets on Unix (`1,024` on Windows).

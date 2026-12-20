<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/assets/banner-light.svg">
  <img alt="TalonSearch — Sub-millisecond Rust search engine with SIMD-BP128 postings, Zstd dictionaries, hybrid live WAL/SHM sync, PostgreSQL CDC, and a zero-dependency TypeScript client" src="docs/assets/banner-light.svg" width="880" height="180">
</picture>

[![CI](https://github.com/bompus/talonsearch/actions/workflows/ci.yml/badge.svg)](https://github.com/bompus/talonsearch/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

**TalonSearch** is a high-performance Rust full-text search engine built for sub-millisecond queries, tiny on-disk footprints, and instant write-to-search freshness. It combines **SIMD-BP128** block-max postings (`BM25+`), **Zstd trained-dictionary compression** (`zstd_dict3_cold9`), a **32-key front-coded term dictionary**, **Roaring bitmap** ACL/range filters, a lock-free **64-byte `state.shm`** live WAL sync protocol for zero-copy multi-process readers, a native **PostgreSQL `pgoutput` logical-replication CDC** consumer, and a **zero-dependency TypeScript client** (`fetch` HTTP/UDS, persistent IPC, `bun:ffi` embedded/hybrid reader, and Elysia route helper).

---

## Measured performance

Measured on **200,000 synthetic Zipfian documents (`233.06 MB` raw JSONL)**, 12 build threads, release build (`bench/results/latest.json`, reproduced by `bun run bench:full`):

- **Index build:** `1.69 s` (`~118k docs/s`, `138 MB/s` raw JSONL)
- **Index size on disk:** `89.12 MB` (`0.38×` raw JSONL — includes inverted index, positions, trigrams, Roaring filters, and Zstd doc store)
- **Keyword query p50:** `0.0206 ms` (`20.6 µs`) embedded FFI · `0.0204 ms` (`20.4 µs`) hybrid `read_only_live` · `0.0302 ms` (`30.2 µs`) IPC UDS · `0.0444 ms` (`44.4 µs`) HTTP UDS

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/speed-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/speed-light.svg">
  <img alt="TalonSearch transport latency comparison across embedded FFI, hybrid read_only_live, IPC UDS, and HTTP UDS" src="docs/speed-light.svg" width="740">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/queries-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/queries-light.svg">
  <img alt="TalonSearch query archetype p50 latency across 9 search workloads" src="docs/queries-light.svg" width="740">
</picture>

| Query archetype                                    | Native FFI p50 (ms) | Notes                                          |
| -------------------------------------------------- | ------------------: | ---------------------------------------------- |
| Rare term (`subpoena`)                             |            `0.0031` | Exact total count                              |
| Infix (`@(title,code) *ueen*`)                     |            `0.0035` | Trigram gram postings + verification           |
| English stemming (`nurses`)                        |            `0.0127` | Snowball EN stemmer (`StemmerMode::English`)   |
| Common keyword (`overtime`)                        |            `0.0206` | Block-Max WAND early termination               |
| Fuzzy typo (`reimbursment~1`)                      |            `0.0638` | Damerau-Levenshtein over front-coded dict      |
| Exact phrase (`"paid family leave"`)               |            `0.0664` | Title-weighted `2.5×` phrase boost + positions |
| ACL + range filter (`tenant_id`, `status`, `year`) |            `0.1965` | Roaring bitmap intersection                    |
| Boolean OR + proximity (`family \| leave`)         |            `0.2150` | Title-weighted `3×` proximity scoring          |
| Phrase + snippet highlight (`20` hits)             |            `0.5748` | Zstd-dict docstore decode + `<mark>` snippet   |

See [docs/benchmarks.md](docs/benchmarks.md) for methodology, commands, and release-gate verification (`node bench/check-benchmarked.mjs`).

---

## Quick start

### 1. Build the Rust workspace

```bash
cargo build --release --workspace
```

Produces `target/release/talonsearchd` (multi-index daemon) and `target/release/libtalonsearch_ffi.so` (or `.dylib` / `.dll` C-ABI library).

### 2. Zero-dependency TypeScript client (`packages/talonsearch`)

```ts
import { TalonHttpClient } from "talonsearch";
import { TalonNativeIndex } from "talonsearch/native";

// Option A: In-process embedded FFI (or zero-copy read_only_live alongside talonsearchd)
const index = TalonNativeIndex.openReadOnlyLive(
  "./target/release/libtalonsearch_ffi.so",
  "./data/articles",
);
const live = index.search('"paid family leave"', {
  limit: 20,
  filter: { tenant_id: 7, status: "active", year_min: 2023 },
});
index.close();

// Option B: HTTP/1.1 over TCP or Unix domain socket (native fetch, zero runtime dependencies)
const client = new TalonHttpClient({ baseUrl: "http://127.0.0.1:7700" });
const hits = await client.search("articles", "nurses", { limit: 10 });
```

Also included: `TalonIpcClient` (persistent line-framed TCP/UDS socket) and `registerTalonRoutes` (drop-in Elysia router helper).

### 3. Multi-index daemon (`talonsearchd`)

```bash
./target/release/talonsearchd \
  --data-dir ./data \
  --http 127.0.0.1:7700 \
  --http-unix /tmp/talonsearch-http.sock \
  --ipc-unix /tmp/talonsearch-ipc.sock
```

Endpoints: `GET /health`, `GET /indexes`, `POST /indexes/:name`, `POST /indexes/:name/search`, `POST /indexes/:name/documents`, `DELETE /indexes/:name/documents/:id`, `POST /indexes/:name/compact`.

### 4. PostgreSQL `pgoutput` CDC (`talonsearch-pg-cdc`)

`crates/talonsearch-pg-cdc` decodes PostgreSQL logical-replication `pgoutput` v1 binary protocol frames (`Begin`, `Commit`, `Relation`, `Insert`, `Update`, `Delete`, `Truncate`), maps table columns into TalonSearch documents via `TableMapping`, applies mutations directly to `TalonEngine`, updates `state.shm` for instant visibility in `open_read_only_live` readers, and persists atomic LSN checkpoints (`lsn.checkpoint`).

---

## Architecture & workspace layout

| Path                                                     | Role                                                                                                                                                              |
| -------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [`crates/talonsearch-core`](crates/talonsearch-core)     | Core index format, SIMD-BP128 postings, Zstd-dict codec, 32-key front-coded dict, Roaring filters, `state.shm` live sync, query parser & BM25+ / proximity scorer |
| [`crates/talonsearch-ffi`](crates/talonsearch-ffi)       | C-ABI `cdylib` (`talon_open`, `talon_open_read_only_live`, `talon_exec_json`, …) for Bun/Node/Python/Go FFI                                                       |
| [`crates/talonsearchd`](crates/talonsearchd)             | Multi-index daemon serving HTTP/1.1 (TCP + Unix socket) and line-framed IPC (TCP + Unix socket)                                                                   |
| [`crates/talonsearch-pg-cdc`](crates/talonsearch-pg-cdc) | PostgreSQL `pgoutput` v1 binary protocol decoder + `CdcProcessor` with atomic `lsn.checkpoint`                                                                    |
| [`packages/talonsearch`](packages/talonsearch)           | Zero-dependency TypeScript/Bun/Node client (`http`, `native`, `ipc`, `elysia`)                                                                                    |
| [`conformance/`](conformance)                            | Cross-transport parity tests asserting identical hits across embedded FFI, live reader, IPC, and HTTP                                                             |
| [`bench/`](bench)                                        | Reproducible benchmark runner, SVG chart generator, and release/README number-drift gate                                                                          |
| [`docs/`](docs)                                          | [Guide](docs/guide.md), [Benchmarks](docs/benchmarks.md), and dual-theme SVG assets                                                                               |

---

## Development & checks

```bash
bun install --frozen-lockfile
bun run check        # format, oxlint, tsrs typecheck, shellcheck/shfmt, cargo clippy -D warnings, cargo test, bun test
bun run bench:quick  # 50k-doc quick benchmark
bun run bench:full   # 200k-doc full benchmark
bun run bench:charts # regenerate docs/*-{dark,light}.svg from bench/results/latest.json
```

---

## Security, contributing & license

- **Security:** See [SECURITY.md](SECURITY.md) for responsible vulnerability disclosure.
- **Contributing:** See [CONTRIBUTING.md](CONTRIBUTING.md) and [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
- **Third-party notices:** See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- **License:** [MIT](LICENSE).

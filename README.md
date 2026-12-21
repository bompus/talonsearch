<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.svg">
    <img alt="TalonSearch — Microsecond search in Rust. Tiny on disk. Live from Postgres." src="docs/assets/banner-light.svg" width="100%">
  </picture>
</h1>

<p align="center">
  <a href="https://github.com/bompus/talonsearch/actions/workflows/ci.yml"><img src="https://github.com/bompus/talonsearch/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT license"></a>
</p>

<p align="center">
  <a href="#why-talonsearch">Why TalonSearch</a>&nbsp;·
  <a href="#benchmarks">Benchmarks</a>&nbsp;·
  <a href="#feature--ranking-comparison">Feature comparison</a>&nbsp;·
  <a href="#quick-start">Quick start</a>&nbsp;·
  <a href="#live-postgresql-cdc">PostgreSQL CDC</a>
</p>

**TalonSearch** is a full-text search engine in Rust built to run embedded in-process, as a shared-memory live reader alongside a writer daemon, or over HTTP (TCP / Unix socket) — with a **zero-dependency TypeScript package** (`talonsearch`, `talonsearch/handler`, and Bun-only `talonsearch/native`) for Node.js, Bun, Deno, and browsers, plus native **PostgreSQL `pgoutput` logical-replication CDC**.

On the same 200,000-document benchmark corpus (`127.17 MB` JSONL), TalonSearch builds in **0.36 s** (`4.5×–39.8×` faster than 9 competing engines), takes **29.51 MB** on disk (**#1 smallest**, `1.5×` smaller than ParadeDB, `5.0×` smaller than Manticore, `7.1×` smaller than Sphinx, `11.8×` smaller than Meilisearch), uses **38.2 MB** steady daemon RSS after all Q1–Q10 queries (`23.2 MB` fresh open, `8.3×–25.6×` less RAM), and passes **all 10/10 query workloads** in **1.3–76.3 µs** embedded (**16.4–108.2 µs** daemon HTTP/UDS) under the **MIT** license.

---

## Why TalonSearch

- **Fastest across every workload.** Pre-decode Block-Max WAND over adaptive PFOR-BP128 postings, zero-Zstd PFOR-BP128 unshifted positions, and Roaring ACL bitmaps keep keyword, stemming, Boolean OR + proximity (`53.9 µs`), phrase (`52.2 µs`), infix (`*ueen*`), fuzzy (`~1`), ACL-filtered (`76.3 µs`), phrase + 20 snippets (`51.5 µs`), and live-write queries under `77 µs` embedded (`16–108 µs` daemon HTTP/UDS) — `2.6×` to `400×` faster than ParadeDB `pg_search`, Manticore RT, Meilisearch, Sphinx, Typesense, SQLite FTS5, and PostgreSQL native search.
- **Smallest on disk and lightest in RAM.** Varint-delta block headers, adaptive PFOR-BP128 postings & flipped mixed TFs, all-single & adaptive sparse/bitmap PFOR positions, streaming Zstd `dict.zst` + delta-varint lazy `infix.zst`, columnar Zstd level-9 docstore blocks, Zstd-compressed `roaring.bin`, inline `df=1` singletons, and `mimalloc` arena purging cut disk footprint to `29.51 MB` (`23%` of raw JSONL) and steady daemon RSS to `38.2 MB` post-query (`23.2 MB` fresh open).
- **Higher-quality, deterministic results.** Multi-field `BM25+` combines a **`3×` title-weighted proximity boost**, **`2.5×` title-phrase boost**, per-index English stemming toggle (keep precision on proper-noun/code indexes while stemming prose indexes), query-time synonyms, exact phrase matching _with_ stemming enabled, arbitrary infix substrings, inline typo tolerance, and deterministic `id` tie-breaking.
- **Zero-IPC live reads + Postgres CDC.** A lock-free 64-byte `state.shm` header lets co-located app processes (`openReadOnlyLive`) read live WAL writes and segment compactions in `~20 µs` with zero socket overhead, while `talonsearch-pg-cdc` streams PostgreSQL `pgoutput` logical replication directly into the index with atomic `lsn.checkpoint` resume.

---

## Benchmarks

### Head-to-head vs 9 competing engines (200,000 docs)

All numbers below come from 3-round alternating isolated runs on the same frozen 200,000-document corpus (`127.17 MB` JSONL, committed in [bench/results/shootout-200k.json](bench/results/shootout-200k.json)).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/compare-disk-dark.svg">
  <img alt="Bar chart comparing index size on disk across TalonSearch and 9 competing search engines on 200,000 documents" src="docs/compare-disk-light.svg" width="760">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/compare-build-dark.svg">
  <img alt="Bar chart comparing full index build time across TalonSearch and 9 competing search engines on 200,000 documents" src="docs/compare-build-light.svg" width="760">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/compare-latency-dark.svg">
  <img alt="Comparison matrix of median query latency across 6 workloads for TalonSearch and 9 competing engines" src="docs/compare-latency-light.svg" width="760">
</picture>

### Self-contained repository benchmark

You can reproduce TalonSearch's own transport and 9-archetype latency suite in one command (`bun run bench:full`). On the built-in 200,000-doc high-entropy Zipfian corpus (`233.06 MB` JSONL, 12 threads, [bench/results/latest.json](bench/results/latest.json)): **0.95 s** build, **73.95 MB** disk (`0.32×` raw), **1.8–27.0 µs** embedded FFI, **26.0 µs** hybrid `read_only_live`, and **53.3 µs** HTTP UDS (`0.029 ms` exact phrase, `0.039 ms` fuzzy `~1`, `0.076 ms` Boolean OR + proximity, `0.162 ms` ACL filtered, `0.222 ms` phrase + 20 snippets).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/speed-dark.svg">
  <img alt="TalonSearch transport latency across embedded FFI, hybrid read_only_live, and HTTP UDS" src="docs/speed-light.svg" width="760">
</picture>

See [docs/benchmarks.md](docs/benchmarks.md) for the complete 10-engine, 10-query table, steady RSS numbers, methodology, and release-gate verification (`bun bench/check-benchmarked.mjs`).

---

## Feature & ranking comparison

| Engine                          | License       |   Caps    | Stem + Phrase  | Infix (`*sub*`) |   Fuzzy (`~1`)   |  ACL Pushdown  | Deterministic  |   Sub-ms Freshness   | Steady RAM (200k) |
| ------------------------------- | ------------- | :-------: | :------------: | :-------------: | :--------------: | :------------: | :------------: | :------------------: | ----------------: |
| **TalonSearch 0.1.0**           | **MIT**       | **10/10** |    **Yes**     |     **Yes**     |     **Yes**      |    **Yes**     |    **Yes**     | **Yes (`10–38 µs`)** |       **38.2 MB** |
| ParadeDB `pg_search 0.28.3`     | AGPL-3.0      |   10/10   |      Yes       |       Yes       |       Yes        |      Yes       | No<sup>1</sup> |   Yes (`0.89 ms`)    |          780.0 MB |
| TigerData `pg_textsearch 1.6.1` | PostgreSQL    |   9/10    | No<sup>2</sup> | Yes<sup>3</sup> | Slow<sup>3</sup> |      Yes       |      Yes       |   Yes (`0.30 ms`)    |          592.0 MB |
| Manticore Search `32.1.3` RT    | GPLv3         |   9/10    |      Yes       |       Yes       |    Buddy only    |      Yes       |      Yes       |   Yes (`0.39 ms`)    |          445.0 MB |
| Meilisearch `1.60.2`            | MIT           |   9/10    |      Yes       |  No (`0` hits)  |       Yes        |      Yes       |      Yes       |    No (`34.3 ms`)    |          723.4 MB |
| Sphinx `3.9.1`                  | Prop./GPL     |   9/10    |      Yes       |       Yes       |        No        |      Yes       |      Yes       | RT only (`0.17 ms`)  |          318.0 MB |
| SQLite `3.54.1` FTS5            | Public Domain |   9/10    |      Yes       |       Yes       |        No        | No (`22.9 ms`) |      Yes       |   Yes (`0.19 ms`)    |          522.5 MB |
| PostgreSQL `19.0` core          | PostgreSQL    |   10/10   |      Yes       |       Yes       | Slow (`149 ms`)  |      Yes       |       No       |   Yes (`0.27 ms`)    |          979.5 MB |
| Typesense `30.2`                | GPLv3         |   9/10    | No<sup>4</sup> |       Yes       |       Yes        |      Yes       |      Yes       |    No (`1.32 ms`)    |          587.8 MB |
| PGroonga `4.1.1`                | PG/LGPL       |   9/10    |      Yes       |       Yes       |        No        |      Yes       |      Yes       |    No (`3.55 ms`)    |          618.7 MB |

<sup>1</sup> Equal BM25 scores vary across rebuilds without an explicit `, id ASC` tie-breaker.
<sup>2</sup> Bag-of-words BM25 index has no positional phrase search.
<sup>3</sup> Requires paired `contrib/pg_trgm`; `pg_trgm <%` fuzzy took `146.4 ms`.
<sup>4</sup> Quoted exact phrase queries returned `0` hits when `stem: true` was enabled on the field.

---

## Quick start

### 1. Build the Rust workspace

```bash
cargo build --release --workspace
```

Produces `target/release/talonsearchd` (multi-index daemon), `target/release/talonsearch-pg-cdc` (live PostgreSQL CDC streamer), and `target/release/libtalonsearch_ffi.so` (or `.dylib` / `.dll` C-ABI library).

### 2. Zero-dependency TypeScript package (`packages/talonsearch`)

```ts
import { TalonHttpClient } from "talonsearch";
import { createTalonHandler } from "talonsearch/handler";
import { TalonNativeIndex } from "talonsearch/native"; // Bun-only (bun:ffi)

// Option A: Zero-IPC in-process reader synced live via state.shm (Bun; auto-resolves @talonsearch/<os>-<arch>)
const index = TalonNativeIndex.openReadOnlyLive("./data/articles");
const live = index.search('"paid family leave"', {
  limit: 20,
  filter: { tenant_id: 7, status: "active", year_min: 2023 },
});
index.close();

// Option B: Universal HTTP/1.1 client (works on Node >=22.12, Bun, Deno, and browsers)
const client = new TalonHttpClient({ baseUrl: "http://127.0.0.1:7700" });
const hits = await client.search("articles", "nurses", { limit: 10 });

// Option C: Drop-in Web Fetch / Node http.Server handler with server-enforced ACLs
export const GET = createTalonHandler(
  { client, index: "articles" },
  {
    authorize: async (req) => ({ filter: { tenant_id: getTenantFromSession(req) } }),
  },
);
```

### 3. Multi-index daemon (`talonsearchd`)

```bash
./target/release/talonsearchd \
  --data-dir ./data \
  --http 127.0.0.1:7700 \
  --http-unix /tmp/talonsearch-http.sock
```

Endpoints: `GET /health`, `GET /indexes`, `POST /indexes/:name`, `DELETE /indexes/:name`, `GET /indexes/:name/stats`, `GET /indexes/:name/search?q=...`, `POST /indexes/:name/search`, `POST /indexes/:name/documents`, `DELETE /indexes/:name/documents/:id`, `POST /indexes/:name/compact`.

For AI coding assistants and LLM tooling, see [llms.txt](llms.txt) for a compact architecture and API map.

---

## Live PostgreSQL CDC

`talonsearch-pg-cdc` speaks the PostgreSQL v3 logical-replication wire protocol (`replication=database`, `pgoutput` v1 binary protocol, `SCRAM-SHA-256` auth, and `rustls` TLS) with zero external database drivers. Pass `--backfill` on first run to stream a snapshot-consistent `COPY ... TO STDOUT` initial load before switching seamlessly to live WAL streaming (`INSERT`/`UPDATE`/`DELETE`), `StandbyStatusUpdate` acks, `state.shm` live visibility, and crash-safe `lsn.checkpoint` resume:

```bash
PGPASSWORD=... ./target/release/talonsearch-pg-cdc \
  --host 127.0.0.1 --port 5432 --user cdc_user --database app \
  --sslmode prefer --slot talon_slot --publication talon_pub \
  --create-slot --backfill \
  --index-dir ./data/articles --mapping ./mapping.json
```

---

## Workspace layout

| Path                                                     | Role                                                                                                                                                                                                                       |
| -------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [`crates/talonsearch-core`](crates/talonsearch-core)     | Core Segment v2.1 format, adaptive PFOR-BP128 postings & positions, columnar Zstd docstore, streaming `dict.zst`/delta-varint `infix.zst`, Roaring filters, `state.shm` live sync, query parser & BM25+ / proximity scorer |
| [`crates/talonsearch-ffi`](crates/talonsearch-ffi)       | C-ABI `cdylib` (`talon_open`, `talon_open_read_only_live`, `talon_search_fast`, `talon_exec_json`, …)                                                                                                                      |
| [`crates/talonsearchd`](crates/talonsearchd)             | Multi-index daemon (`mimalloc`) serving HTTP/1.1 over TCP and Unix domain sockets                                                                                                                                          |
| [`crates/talonsearch-pg-cdc`](crates/talonsearch-pg-cdc) | PostgreSQL `pgoutput` v1 decoder, `SCRAM-SHA-256`/TLS `START_REPLICATION` CLI, snapshot `COPY` backfill, and LSN checkpointing                                                                                             |
| [`packages/talonsearch`](packages/talonsearch)           | Zero-dependency TypeScript package (`talonsearch` HTTP client, `talonsearch/handler` Fetch + Node adapters, and Bun-only `talonsearch/native` FFI)                                                                         |
| [`conformance/`](conformance)                            | Cross-transport parity tests across embedded FFI, live reader, and HTTP TCP/UDS                                                                                                                                            |
| [`bench/`](bench)                                        | Reproducible benchmark runner, SVG chart generator, and release/README number-drift gate                                                                                                                                   |
| [`docs/`](docs)                                          | [Guide](docs/guide.md), [Benchmarks](docs/benchmarks.md), and dual-theme SVG assets                                                                                                                                        |

---

## Development & checks

```bash
bun install --frozen-lockfile
bun run check        # oxfmt, oxlint, tsrs, shellcheck/shfmt, cargo clippy -D warnings, cargo test, bun test
bun run bench:quick  # 50k-doc quick benchmark
bun run bench:full   # 200k-doc full benchmark
bun run bench:charts # regenerate all docs/*-{dark,light}.svg charts from bench/results/*.json
```

---

## Security, contributing & license

- **Security:** See [SECURITY.md](SECURITY.md) for responsible vulnerability disclosure.
- **Contributing:** See [CONTRIBUTING.md](CONTRIBUTING.md) and [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
- **Third-party notices:** See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- **License:** [MIT](LICENSE).

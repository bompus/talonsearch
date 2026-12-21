<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.svg?v=1">
    <img alt="talonsearch: Full-text search in Rust. Embedded, HTTP, SQLite, and live CDC." src="docs/assets/banner-light.svg?v=1" width="100%">
  </picture>
</h1>

<p align="center">
  <a href="https://github.com/bompus/talonsearch/actions/workflows/ci.yml"><img src="https://github.com/bompus/talonsearch/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
  <a href="LICENSE"><img src="https://badgen.net/badge/license/MIT/blue" alt="MIT license"></a>
</p>

<p align="center">
  <a href="#why-talonsearch">Why TalonSearch</a>&nbsp;·
  <a href="#benchmarks">Benchmarks</a>&nbsp;·
  <a href="#feature--ranking-comparison">Feature comparison</a>&nbsp;·
  <a href="#quick-start">Quick start</a>&nbsp;·
  <a href="#live-cdc-and-sqlite-extension">CDC &amp; SQLite</a>
</p>

**TalonSearch** is a full-text search engine in Rust built to run embedded in-process, as a shared-memory live reader alongside a writer daemon, inside SQLite as a loadable virtual-table extension (`USING talonsearch(...)`), or over HTTP (TCP / Unix socket) — with **zero-dependency clients** for **TypeScript / JS** (`talonsearch`, `talonsearch/handler`, Bun + Node.js `talonsearch/native`), **PHP** (`ext-ffi` + `ext-curl` TCP/UDS), **Python** (`ctypes` + `http.client` TCP/UDS), and **Go** (pure-Go TCP/UDS + runtime-loaded `NativeIndex` FFI), plus native **PostgreSQL `pgoutput`** and **MySQL / MariaDB Binlog v4** CDC streamers. Documents use a fixed, typed schema (`id: u64`, `tenant_id: u32`, `category`, `status`, `year: u32`, `code`, `title`, `body`) designed for multi-tenant application and SaaS search.

On the same 200,000-document benchmark corpus (`127.17 MB` JSONL), TalonSearch builds in **0.24 s** (`6.2×–59.8×` faster than 11 competing engines including Elasticsearch 9.6 and Apache Solr 9.11), takes **32.99 MB** on disk (**#1 smallest**, `1.35×` smaller than ParadeDB/Solr, `1.43×` smaller than Elasticsearch, `4.5×` smaller than Manticore, `6.4×` smaller than Sphinx, `10.6×` smaller than Meilisearch), uses **33.4 MB** steady daemon RSS after all Q1–Q10 queries (`9.5×–46.9×` less RAM than competitors), and passes **all 10/10 query workloads** in **1.7–38.7 µs** embedded (**7.9–44.7 µs** daemon HTTP/UDS) under the **MIT** license. At **10,000,000 documents** (`6,544.8 MiB` / `6.39 GiB` raw JSONL), TalonSearch builds in **18.2 s** (`549k docs/sec`, `359 MB/s`), takes **2,099.6 MiB** (`2.05 GiB`) on disk (`220 B/doc`), uses **559.8 MB** steady daemon RAM, and answers rare terms in `7.5 µs`, stemmed queries in `24.7 µs`, Boolean OR + proximity in `25.7 µs`, exact phrases in `36.5 µs`, common keywords in `53.3 µs` (`80.2 µs` daemon), random `getDoc` in `5.8 µs`, and live write-to-search in `7.5 µs`.

## Why TalonSearch

- **Fastest on 9 of 10 benchmarked Q1–Q10 workloads (10/10 passing).** Index-time DocID clustering (`(tenant_id, status, year DESC, id)`), stride-level `max_qtf` & title/code skip tables, compact title-only posting/position streams, exact title-first Block-Max WAND with inline proximity over adaptive PFOR-BP128 postings, zero-Zstd positions, Rayon parallel multi-segment fan-out, and cached Roaring ACL bitmaps keep keyword (`2.2 µs`), stemming (`3.9 µs`), Boolean OR + proximity (`16.1 µs`), phrase (`19.9 µs`), infix (`7.9 µs`), ACL-filtered (`5.3 µs`), fuzzy (`5.3 µs`), phrase + 20 snippets (`38.7 µs`), and live-write (`5.6 µs`) queries in single- to low-double-digit microseconds embedded (**7.9–44.7 µs** over pooled HTTP/1.1 Unix sockets).
- **Smallest on disk and lightest in RAM.** 16-byte `TermMeta` (`-50%` dictionary RAM), varint-delta block headers, adaptive PFOR-BP128 postings & flipped mixed TFs, all-single & adaptive sparse/bitmap PFOR positions, shared-wave streaming Zstd dictionaries, columnar Zstd level-9 8-doc docstore blocks (configurable `4 | 8 | 16`), inline `df=1` singletons, flat byte-arena parallel builds, tiered multi-segment `O(N_L0)` flushes (`12.6 ms` for 1,000 docs), non-contiguous wave-bounded compaction, and `mimalloc` arena purging keep disk footprint at `32.99 MB` (`26%` of raw JSONL) and steady daemon RSS at `33.4 MB` post-query (`559.8 MB` at 10,000,000 docs), while the `epoll`/`poll` idle keep-alive multiplexer holds up to 10,000 concurrent idle keep-alive sockets cleanly.
- **Full-featured, deterministic ranking.** Multi-field `BM25F` with index-time and **query-time `field_weights`**, **`3×` title-weighted proximity**, **`2.5×` title-phrase boost**, global cross-segment IDF parity, **18 Snowball stemmer languages** + exact `"none"` mode, query-time synonyms, exact & slop phrases (`"a b"~3`), prefix (`pol*`) with snippets, single and multi-term infix (`*sub*`, `*a*|*b*`, `*a* *b*`), inline fuzzy (`~1`/`~2`), boolean exclusion (`-term`/`NOT`), single-field scopes (`@title`/`@code`/`@body`), richer `IN`/`NOT IN` filters + match-all (`q=""`), custom `sort_by` (`year_desc`/`year_asc`/`id_asc`/`id_desc`), multi-term cluster snippets, `explain: true` score breakdowns, and deterministic composite tie-breaking (`(tenant_id, status, year DESC, id)`, which reduces to `id ASC` within any tenant/status/year group).
- **Zero-IPC live reads (Bun + Node.js), SQLite virtual table & database CDC.** A lock-free 64-byte `state.shm` header lets co-located Bun (`bun:ffi`), Node.js (zero-dep Node-API `process.dlopen`, `2.3 µs` on 200k docs — `132×` faster than Node HTTP), PHP, Python, Go, and SQLite (`libtalonsearch_sqlite`) processes read live WAL writes, flushes, and compactions with zero socket overhead, while `talonsearch-pg-cdc` (PostgreSQL `pgoutput`) and `talonsearch-mysql-cdc` (MySQL / MariaDB Binlog v4) stream live database changes directly into isolated per-table indexes with durable checkpoint resume.

## Benchmarks

### Head-to-head vs 11 competing engines (200,000 docs)

All numbers below come from 3-round alternating isolated runs on the same frozen 200,000-document corpus (`127.17 MB` JSONL, committed in [bench/results/shootout-200k.json](bench/results/shootout-200k.json)), including **Elasticsearch 9.6.0** and **Apache Solr 9.11.0**.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/compare-disk-dark.svg?v=1">
  <img alt="Bar chart comparing index size on disk across TalonSearch and 11 competing search engines on 200,000 documents" src="docs/compare-disk-light.svg?v=1" width="100%">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/compare-build-dark.svg?v=1">
  <img alt="Bar chart comparing full index build time across TalonSearch and 11 competing search engines on 200,000 documents" src="docs/compare-build-light.svg?v=1" width="100%">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/compare-latency-dark.svg?v=1">
  <img alt="Comparison matrix of median query latency across 6 workloads for TalonSearch and 11 competing engines" src="docs/compare-latency-light.svg?v=1" width="100%">
</picture>

### Multi-million-document scaling (200K → 10M docs)

Bounded-RAM `256 MiB` build waves and Rayon parallel multi-segment fan-out scale linearly from 200,000 to **10,000,000 documents** (`6,544.8 MiB` / `6.39 GiB` raw JSONL) at **`549,058 docs/sec`** (`18.2 s` build), keeping index disk at **2,099.6 MiB** (`2.05 GiB`, `220 B/doc`, `0.32×` raw), steady daemon RAM at **559.8 MB**, Boolean OR + proximity at **25.7 µs**, exact phrases at **36.5 µs**, ACL filters at **72.3 µs**, fuzzy at **75.5 µs**, and live write-to-search freshness at **7.5 µs** ([bench/results/scaling-10m.json](bench/results/scaling-10m.json)).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/scaling-dark.svg?v=1">
  <img alt="Scaling matrix for TalonSearch from 200,000 to 10,000,000 documents showing build time, disk size, daemon RAM, and query latencies" src="docs/scaling-light.svg?v=1" width="100%">
</picture>

### Self-contained repository benchmark

You can reproduce TalonSearch's own transport and 9-archetype latency suite in one command (`bun run bench:full`). On the built-in 200,000-doc high-entropy Zipfian corpus (`233.06 MB` JSONL, 12 threads, [bench/results/latest.json](bench/results/latest.json)): **0.73 s** build, **77.04 MB** disk (`0.33×` raw), **2.2–19.0 µs** embedded FFI across Q1–Q8 (`3.7 µs` Boolean OR + proximity, `5.0 µs` exact phrase, `17.2 µs` ACL filtered, `19.0 µs` fuzzy `~1`), **122.5 µs** phrase + 20 snippets, **11.0 µs** hybrid `read_only_live`, and **19.6 µs** pooled HTTP UDS.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/speed-dark.svg?v=1">
  <img alt="TalonSearch transport latency across embedded FFI, hybrid read_only_live, and HTTP UDS" src="docs/speed-light.svg?v=1" width="100%">
</picture>

See [docs/benchmarks.md](docs/benchmarks.md) for the complete 12-engine, 10-query table, steady RSS numbers, methodology, and release-gate verification (`bun bench/check-benchmarked.mjs`).

## Feature & ranking comparison

| Engine                          | License       |   Caps    | Stem + Phrase  | Infix (`*sub*`) |   Fuzzy (`~1`)   |  ACL Pushdown  | Deterministic  |  Sub-ms Freshness   | Steady RAM (200k) |
| ------------------------------- | ------------- | :-------: | :------------: | :-------------: | :--------------: | :------------: | :------------: | :-----------------: | ----------------: |
| **TalonSearch 0.1.0**           | **MIT**       | **10/10** |    **Yes**     |     **Yes**     |     **Yes**      |    **Yes**     |    **Yes**     | **Yes (`6–35 µs`)** |       **33.4 MB** |
| Elasticsearch `9.6.0`           | ELv2/AGPL     |   10/10   |      Yes       |       Yes       |       Yes        |      Yes       |      Yes       |   No (`7.56 ms`)    |        1,488.0 MB |
| Apache Solr `9.11.0`            | Apache-2.0    |   10/10   |      Yes       |       Yes       |       Yes        |      Yes       |      Yes       |   No (`6.99 ms`)    |        1,567.1 MB |
| ParadeDB `pg_search 0.28.3`     | AGPL-3.0      |   10/10   |      Yes       |       Yes       |       Yes        |      Yes       | No<sup>1</sup> |   Yes (`0.89 ms`)   |          780.0 MB |
| TigerData `pg_textsearch 1.6.1` | PostgreSQL    |   9/10    | No<sup>2</sup> | Yes<sup>3</sup> | Slow<sup>3</sup> |      Yes       |      Yes       |   Yes (`0.30 ms`)   |          592.0 MB |
| Manticore Search `32.1.3` RT    | GPLv3         |   9/10    |      Yes       |       Yes       |    Buddy only    |      Yes       |      Yes       |   Yes (`0.39 ms`)   |          445.0 MB |
| Meilisearch `1.60.2`            | MIT           |   9/10    |      Yes       |  No (`0` hits)  |       Yes        |      Yes       |      Yes       |   No (`34.3 ms`)    |          723.4 MB |
| Sphinx `3.9.1`                  | Prop./GPL     |   9/10    |      Yes       |       Yes       |        No        |      Yes       |      Yes       | RT only (`0.17 ms`) |          318.0 MB |
| SQLite `3.54.1` FTS5            | Public Domain |   9/10    |      Yes       |       Yes       |        No        | No (`22.9 ms`) |      Yes       |   Yes (`0.19 ms`)   |          522.5 MB |
| PostgreSQL `19.0` core          | PostgreSQL    |   10/10   |      Yes       |       Yes       | Slow (`149 ms`)  |      Yes       |       No       |   Yes (`0.27 ms`)   |          979.5 MB |
| Typesense `30.2`                | GPLv3         |   9/10    | No<sup>4</sup> |       Yes       |       Yes        |      Yes       |      Yes       |   No (`1.32 ms`)    |          587.8 MB |
| PGroonga `4.1.1`                | PG/LGPL       |   9/10    |      Yes       |       Yes       |        No        |      Yes       |      Yes       |   No (`3.55 ms`)    |          618.7 MB |

<sup>1</sup> Equal BM25 scores vary across rebuilds without an explicit `, id ASC` tie-breaker.
<sup>2</sup> Bag-of-words BM25 index has no positional phrase search.
<sup>3</sup> Requires paired `contrib/pg_trgm`; `pg_trgm <%` fuzzy took `146.4 ms`.
<sup>4</sup> Quoted exact phrase queries returned `0` hits when `stem: true` was enabled on the field.

## Quick start

### 1. Build the Rust workspace

```bash
cargo build --release --workspace
```

Produces `target/release/talonsearchd` (multi-index daemon), `target/release/talonsearch-pg-cdc` (PostgreSQL CDC streamer), `target/release/talonsearch-mysql-cdc` (MySQL/MariaDB binlog CDC streamer), `target/release/libtalonsearch_ffi.{so,dylib,dll}` (C-ABI + Node-API library), and `target/release/libtalonsearch_sqlite.{so,dylib,dll}` (loadable SQLite virtual-table extension).

### 2. Zero-dependency TypeScript package (`packages/talonsearch`)

```ts
import { TalonHttpClient } from "talonsearch";
import { createTalonHandler } from "talonsearch/handler";
import { TalonNativeIndex } from "talonsearch/native"; // Bun (bun:ffi) + Node.js (zero-dep Node-API)

// Option A: Zero-IPC in-process reader synced live via state.shm (Bun + Node.js; auto-resolves @talonsearch/<os>-<arch>)
using index = TalonNativeIndex.openReadOnlyLive("./data/articles");
const live = index.search('"paid family leave"', {
  limit: 20,
  filter: { tenant_id: 7, status: "active", year_min: 2023 },
});

// Option B: Universal HTTP/1.1 client (works on Node >=22.12, Bun, Deno, and browsers)
const client = new TalonHttpClient({ baseUrl: "http://127.0.0.1:7700" });
const hits = await client.search("articles", "nurses", { limit: 10 });

// Option C: Drop-in Web Fetch / Node http.Server handler with server-enforced ACLs
export const GET = createTalonHandler(
  { client, index: "articles" },
  {
    authorize: async (req) => ({ tenant_id: getTenantFromSession(req) }),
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

Endpoints: `GET /`, `GET /health`, `GET /indexes`, `POST /indexes/:name`, `DELETE /indexes/:name`, `GET /indexes/:name/stats`, `GET /indexes/:name/search?q=...`, `POST /indexes/:name/search`, `POST /indexes/:name/msearch`, `POST /indexes/:name/documents` (append `?mode=segment` for bulk segment ingest), `POST /indexes/:name/documents/get`, `DELETE /indexes/:name/documents`, `GET /indexes/:name/documents/:id`, `DELETE /indexes/:name/documents/:id`, `POST /indexes/:name/flush`, `POST /indexes/:name/compact`. `talonsearchd` has no built-in authentication — bind to loopback (`127.0.0.1`) or a local Unix socket, or front with an authenticated reverse proxy ([SECURITY.md](SECURITY.md)).

For AI coding assistants and LLM tooling, see [llms.txt](llms.txt) for a compact architecture and API map.

## Live CDC and SQLite extension

### PostgreSQL (`talonsearch-pg-cdc`) and MySQL / MariaDB (`talonsearch-mysql-cdc`)

Both CDC connectors speak their native wire protocols in pure Rust (`rustls` TLS, zero C database drivers), support per-table `index_dir`/`index_schema` isolation, `backfill_where` + `soft_delete_col`/`soft_delete_value` rules, bounded reconnect backoff, `state.shm` live visibility, and crash-safe WAL-synced checkpoints:

```bash
# PostgreSQL pgoutput logical replication (--failover-slot supported on PG 17+)
PGPASSWORD=... ./target/release/talonsearch-pg-cdc \
  --host 127.0.0.1 --port 5432 --user cdc_user --database app \
  --sslmode prefer --slot talon_slot --publication talon_pub \
  --create-slot --backfill \
  --index-dir ./data --mapping ./mapping.json

# MySQL 5.7/8.x & MariaDB 10.x/11.x Binlog v4 row-based replication
MYSQL_PWD=... ./target/release/talonsearch-mysql-cdc \
  --host 127.0.0.1 --port 3306 --user cdc_user --database app \
  --sslmode prefer --backfill \
  --index-dir ./data --mapping ./mapping.json
```

### Loadable SQLite virtual-table extension (`talonsearch-sqlite`)

Load `libtalonsearch_sqlite.{so,dylib,dll}` into `sqlite3`, Python `sqlite3`, or `bun:sqlite` for FTS5-style `MATCH` queries, BM25F scoring, multi-term/prefix snippets, pushed-down Roaring filters, transactional `INSERT`/`UPDATE`/`DELETE`, and `mode='ro_live'` `state.shm` sync alongside a writer:

```sql
.load ./target/release/libtalonsearch_sqlite
CREATE VIRTUAL TABLE docs USING talonsearch(path='./data/articles', stemmer='english', min_infix_len=2);
SELECT rowid, score, title, snippet FROM docs WHERE docs MATCH 'family leave' AND tenant_id = 7 LIMIT 10;
```

## Workspace layout

| Path                                                             | Role                                                                                                                                                                                                                                                                           |
| ---------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| [`crates/talonsearch-core`](crates/talonsearch-core)             | Core Segment v2.2 format, 16-byte `TermMeta`, compact title-only index, adaptive PFOR-BP128 postings & positions, columnar 8-doc Zstd docstore, streaming `dict.zst`/delta-varint `infix.zst`, Roaring filters, `state.shm` live sync, query parser & BM25F / proximity scorer |
| [`crates/talonsearch-ffi`](crates/talonsearch-ffi)               | C-ABI & zero-dependency Node-API `cdylib` (`talon_open`, `talon_open_or_create`, `talon_open_read_only_live`, `talon_search_fast`, `talon_exec_json`, `talon_version`, `talon_build_info`, …)                                                                                  |
| [`crates/talonsearch-sqlite`](crates/talonsearch-sqlite)         | Zero-dependency loadable SQLite virtual-table extension (`USING talonsearch(...)`, `MATCH`, `score`, `snippet`, pushed-down filters, `ro_live` `state.shm` sync)                                                                                                               |
| [`crates/talonsearchd`](crates/talonsearchd)                     | Multi-index daemon (`mimalloc`) serving HTTP/1.1 over TCP and Unix domain sockets                                                                                                                                                                                              |
| [`crates/talonsearch-cdc-common`](crates/talonsearch-cdc-common) | Shared `rustls` TLS, URL parsing, atomic checkpoint persistence, and multi-table engine bootstrap helpers used by both CDC connectors                                                                                                                                          |
| [`crates/talonsearch-pg-cdc`](crates/talonsearch-pg-cdc)         | PostgreSQL `pgoutput` v1 decoder, `SCRAM-SHA-256`/TLS `START_REPLICATION` CLI, snapshot `COPY` backfill, per-table isolation, soft-delete rules, PG 17+ failover slots, and LSN checkpointing                                                                                  |
| [`crates/talonsearch-mysql-cdc`](crates/talonsearch-mysql-cdc)   | Pure-Rust MySQL 5.7/8.x & MariaDB 10.x/11.x Binlog v4 row-based CDC decoder, TLS/auth streamer, `INFORMATION_SCHEMA` introspection, consistent-snapshot backfill, and durable binlog checkpointing                                                                             |
| [`packages/talonsearch`](packages/talonsearch)                   | Zero-dependency TypeScript package (`talonsearch` HTTP client, `talonsearch/handler` Fetch + Node adapters, and Bun + Node.js `talonsearch/native` FFI/Node-API)                                                                                                               |
| [`packages/php`](packages/php)                                   | Zero-dependency PHP 8.1+ client (`TalonHttpClient` over `ext-curl` TCP/Unix socket + `TalonNativeIndex` over `ext-ffi` with `state.shm` live sync)                                                                                                                             |
| [`packages/python`](packages/python)                             | Zero-dependency Python 3.10+ client (`TalonHttpClient` over stdlib TCP/Unix socket + `TalonNativeIndex` over `ctypes` with `state.shm` live sync)                                                                                                                              |
| [`packages/go`](packages/go)                                     | Zero-dependency Go 1.22+ client (`Client` pure-Go TCP/Unix socket + runtime-loaded `NativeIndex` FFI with `OpenReadOnlyLive` `state.shm` sync)                                                                                                                                 |
| [`conformance/`](conformance)                                    | Cross-transport parity tests across embedded FFI, live reader, and HTTP TCP/UDS                                                                                                                                                                                                |
| [`bench/`](bench)                                                | Reproducible benchmark runner, SVG chart generator, and release/README number-drift gate                                                                                                                                                                                       |
| [`docs/`](docs)                                                  | [Guide](docs/guide.md), [Benchmarks](docs/benchmarks.md), and dual-theme SVG assets                                                                                                                                                                                            |

## Development & checks

```bash
bun install --frozen-lockfile
bun run check        # bun fmt, oxlint, bun --check, shellcheck/shfmt, cargo clippy -D warnings, cargo test, bun test
bun run test:node    # Node.js Node-API + state.shm + writer.lock verification
bun run test:sqlite  # SQLite loadable virtual-table extension end-to-end tests
bun run test:php     # PHP ext-curl + ext-ffi tests (also test:python, test:go)
bun run install:local && bun run install:check  # atomic versioned install into ~/.local/share/talonsearch/current
bun run bench:quick  # 50k-doc quick benchmark
bun run bench:full   # 200k-doc full benchmark
bun run bench:charts # regenerate all docs/*-{dark,light}.svg charts from bench/results/*.json
```

## Sponsoring

TalonSearch is built and maintained by one person. If it saves you time, you can
sponsor it monthly or once through
[GitHub Sponsors](https://github.com/sponsors/bompus), or leave a tip on
[Ko-fi](https://ko-fi.com/bompus).

## Security

See [SECURITY.md](SECURITY.md) for responsible vulnerability disclosure.

## License

MIT. See [LICENSE](LICENSE). `CODE_OF_CONDUCT.md` is the Contributor Covenant under CC BY 4.0; see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). To contribute, see [CONTRIBUTING.md](CONTRIBUTING.md).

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
  <a href="#quick-start">Quick start</a>&nbsp;·
  <a href="#ways-to-run-it">Ways to run</a>&nbsp;·
  <a href="#languages">Languages</a>&nbsp;·
  <a href="#benchmarks">Benchmarks</a>&nbsp;·
  <a href="docs/guide.md">Guide</a>&nbsp;·
  <a href="docs/architecture.md">Architecture</a>
</p>

**TalonSearch is a full-text search engine you can embed inside your app or run as a small server.** It gives you ranked keyword search, exact and slop phrases, typo tolerance, substring matching, highlighted snippets, and multi-tenant filters on one machine.

It is written in Rust, with zero-dependency clients for TypeScript (Bun and Node.js), Python, PHP, and Go. It can also load directly into SQLite, or follow a PostgreSQL or MySQL/MariaDB database and keep the index in sync automatically.

```ts
import { TalonNativeIndex } from "talonsearch/native"; // Bun or Node.js

using index = TalonNativeIndex.openOrCreate("./articles");

index.upsertBatch([
  { id: 1, tenant_id: 7, title: "Paid family leave", body: "Employees qualify after 12 months." },
]);

const res = index.search("family leaves", { filter: { tenant_id: 7 }, include_docs: true });
// finds document 1: "leaves" matches "leave"
```

**Good fit:** searching articles, tickets, products, handbooks, or records in an app with many customers. Tested from 200,000 up to 10,000,000 documents on one machine.

**Not a fit:** arbitrary custom document schemas (every document uses the same [eight fields](#documents)), distributed clusters, vector/semantic search, or Chinese, Japanese, and Korean tokenization.

## Benchmarks

On the same 200,000-document benchmark corpus (`127.17 MB` / `121.28 MiB` JSONL, seed `20261220`), TalonSearch is the smallest on disk, lightest in RAM, fastest to build, and fastest on **9 of 10** query workloads (SQLite FTS5 is faster on Q5 substring search at `3 µs` vs TalonSearch `7.9 µs` embedded / `12.1 µs` daemon):

| 200,000 documents (Protocol v2) | TalonSearch 0.1.0 | Closest of 11 other engines |
| ------------------------------- | ----------------: | --------------------------: |
| Build the index                 |        **0.24 s** |      1.50 s (Elasticsearch) |
| Index on disk                   |      **32.99 MB** |         44.49 MB (ParadeDB) |
| Server memory after all queries |       **33.4 MB** |           318.0 MB (Sphinx) |
| Common-word search (HTTP / UDS) |        **8.4 µs** |      184 µs (pg_textsearch) |

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/compare-latency-dark.svg?v=1">
  <img alt="Comparison matrix of median query latency across 6 workloads for TalonSearch and 11 competing engines" src="docs/compare-latency-light.svg?v=1" width="100%">
</picture>

At **10,000,000 documents** on the exact same corpus generator (`6,086.3 MiB` raw JSONL), TalonSearch builds in **13.7 s** (**732,064 docs/sec**), uses **1,696.6 MiB** (`1.66 GiB`) on disk (`178 B/doc`) and **162.8 MB** steady daemon RAM, and answers common terms in `51.5 µs` (`60.7 µs` daemon), exact phrases in `104.3 µs`, and 20 highlighted snippets in `109.1 µs`. Reproduce the 200,000-doc benchmark locally with `bun run bench:full` (**0.25 s** build, **33.87 MB** disk, `1.2–14.8 µs` embedded Q1–Q8, `28.5 µs` 20 snippets, `9.4 µs` HTTP UDS).

### Feature & ranking comparison

| Engine                | License       | Capabilities (10 workloads)       |   Freshness | RAM (200K) |
| --------------------- | ------------- | --------------------------------- | ----------: | ---------: |
| **TalonSearch 0.1.0** | **MIT**       | **10/10** (all features, det.)    | **6–35 µs** |  **33 MB** |
| Elasticsearch `9.6`   | ELv2/AGPL     | 10/10                             |     7.56 ms |   1,488 MB |
| Apache Solr `9.11`    | Apache-2.0    | 10/10                             |     6.99 ms |   1,567 MB |
| ParadeDB `0.28`       | AGPL-3.0      | 10/10 (non-det. ties)             |     0.89 ms |     780 MB |
| pg_textsearch `1.6`   | PostgreSQL    | 9/10 (no phrases; slow fuzzy)     |     0.30 ms |     592 MB |
| Manticore RT `32.1`   | GPLv3         | 9/10 (fuzzy via Buddy)            |     0.39 ms |     445 MB |
| Meilisearch `1.60`    | MIT           | 9/10 (no `*infix*`)               |     34.3 ms |     723 MB |
| Sphinx `3.9`          | Prop./GPL     | 9/10 (no fuzzy; RT only live)     |     0.17 ms |     318 MB |
| SQLite FTS5 `3.54`    | Public Domain | 9/10 (no fuzzy; no ACL pushdown)  |     0.19 ms |     523 MB |
| PostgreSQL `19` core  | PostgreSQL    | 10/10 (slow fuzzy; non-det. ties) |     0.27 ms |     980 MB |
| Typesense `30.2`      | GPLv3         | 9/10 (no stemmed phrases)         |     1.32 ms |     588 MB |
| PGroonga `4.1`        | PG/LGPL       | 9/10 (no fuzzy)                   |     3.55 ms |     619 MB |

See [docs/benchmarks.md](docs/benchmarks.md) for the full 12-engine, 10-query latency table, 200K–10M scaling table, charts, and methodology.

## Quick start

### 1. Build from source

Requires Rust `1.89+` (and Bun `1.4.4+` or Node.js `22.12+` for the TypeScript SDK):

```bash
cargo build --release --workspace
```

### 2. Embedded in TypeScript (Bun or Node.js)

```ts
import { TalonNativeIndex } from "./packages/talonsearch/src/native.ts";

using index = TalonNativeIndex.openOrCreate("./data/articles", {
  schema: { stemmer: "english", min_infix_len: 2 },
});

index.upsertBatch([
  {
    id: 1,
    tenant_id: 7,
    category: "policy",
    status: "active",
    year: 2026,
    code: "POL-1",
    title: "Paid Family Leave",
    body: "Eligible employees qualify for paid family leave after 12 months.",
  },
]);

const res = index.search('"paid family leave"', {
  filter: { tenant_id: 7, status: "active" },
  highlight_body: true,
  include_docs: true,
});
```

### 3. As an HTTP / Unix-socket server

Start the daemon:

```bash
./target/release/talonsearchd --data-dir ./data --http 127.0.0.1:7700 --http-unix /tmp/talonsearch.sock
```

Create an index, add a document, and search:

```ts
import { TalonHttpClient } from "./packages/talonsearch/src/http.ts";

const client = new TalonHttpClient({ baseUrl: "http://127.0.0.1:7700" });
await client.createIndex("articles", { schema: { stemmer: "english", min_infix_len: 2 } });
await client.upsert("articles", {
  id: 1,
  tenant_id: 7,
  status: "active",
  year: 2026,
  title: "Paid Family Leave",
  body: "Employees qualify after 12 months.",
});
const res = await client.search("articles", "family leave", { filter: { tenant_id: 7 } });
```

See [docs/guide.md](docs/guide.md) for framework handlers (Hono, Elysia, Next.js, Express, Fastify), HTTP routes, SQLite virtual tables, and PostgreSQL / MySQL CDC setup.

## Ways to run it

| Mode                          | Best for                                                  | Notes                                                                 |
| ----------------------------- | --------------------------------------------------------- | --------------------------------------------------------------------- |
| **Embedded in-process**       | Single-process apps, CLIs, desktop tools                  | Zero network hops via `libtalonsearch_ffi` (`bun:ffi`, Node-API, FFI) |
| **HTTP / UDS server**         | Web apps, multiple services, polyglot clients             | `talonsearchd` over TCP or Unix sockets, up to 10k idle connections   |
| **Live shared-memory reader** | Multi-worker app processes reading alongside one writer   | `openReadOnlyLive` tracks WAL writes and compactions via `state.shm`  |
| **Inside SQLite**             | Apps already using SQLite that want faster FTS + ACLs     | Loadable `libtalonsearch_sqlite` virtual table (`USING talonsearch`)  |
| **Database CDC sync**         | Keeping search in sync with PostgreSQL, MySQL, or MariaDB | `talonsearch-pg-cdc` and `talonsearch-mysql-cdc` stream commits live  |

## Documents

Every document uses eight fixed fields (`id` is required; all other fields are optional, and unknown JSON keys are rejected with `400` so typos never vanish silently):

| Field       | Type     | Role                                                               |
| ----------- | -------- | ------------------------------------------------------------------ |
| `id`        | `u64`    | Unique document ID (kept `<= 2^53 - 1` in JS/TS for safe `Number`) |
| `tenant_id` | `u32`    | Account / workspace ID for fast multi-tenant isolation and facets  |
| `category`  | `string` | Record type or bucket filter and facet                             |
| `status`    | `string` | Lifecycle filter and facet (for example `active`, `draft`)         |
| `year`      | `u32`    | Numeric range filter, facet, and `year_desc` / `year_asc` sorting  |
| `code`      | `string` | High-weight identifier (`2.5×` default), such as a SKU or slug     |
| `title`     | `string` | Highest-weight text (`3.0×` default + title-weighted proximity)    |
| `body`      | `string` | Full body text (`1.0×` default), stored compressed for snippets    |

Map your domain fields onto these eight columns (for example SKU → `code`, product name → `title`, account → `tenant_id`) and keep extra metadata in your primary database, looking it up by `id`.

## Languages

| Language            | Package & docs                                         | Transports                                                    |
| ------------------- | ------------------------------------------------------ | ------------------------------------------------------------- |
| **TypeScript / JS** | [packages/talonsearch](packages/talonsearch/README.md) | `fetch` HTTP/UDS, Fetch & Node handlers, Bun FFI, Node-API    |
| **Python**          | [packages/python](packages/python/README.md)           | stdlib HTTP/UDS + `ctypes` native FFI (`open_read_only_live`) |
| **PHP**             | [packages/php](packages/php/README.md)                 | `ext-curl` HTTP/UDS + `ext-ffi` native (`openReadOnlyLive`)   |
| **Go**              | [packages/go](packages/go/README.md)                   | pure-Go `net/http` TCP/UDS + runtime-loaded `NativeIndex`     |

## Search features

- **Ranked multi-field search:** BM25F scoring with index-time and query-time `field_weights`, `3×` title-weighted proximity, and `2.5×` title-phrase boosts.
- **Query operators:** default OR with proximity, explicit `AND`, exclusion (`-term` / `NOT`), field scopes (`@title`, `@code`, `@body`, `@(title,code)`), and match-all (`""` / `*`).
- **Phrases, prefixes, substrings, and typos:** exact and slop phrases (`"a b"~3`), prefix (`pol*`), single and multi-term infix (`*sub*`, `*a*|*b*`, `*a* *b*`), and edit-distance 1–2 fuzzy (`term~1`).
- **18 stemmer languages + synonyms:** Snowball stemmers for European, Arabic, Tamil, and Turkish languages, plus `"none"` for exact SKU/admin matching and query-time synonyms.
- **Fast filters, facets, and sorting:** `tenant_id` / `tenant_ids`, `status` / `statuses` / `exclude_statuses`, `category` / `categories` / `exclude_categories`, `year_min` / `year_max`, facet counts, and `relevance` / `year_*` / `id_*` sorting.
- **Snippets, hydration, and explanations:** multi-term cluster snippets (`highlight_body: true`), one-round-trip `include_docs: true`, pagination (`offset`, `need_exact_total`), and `explain: true` score breakdowns.
- **Live durability:** single-writer `writer.lock`, WAL updates with auto-flush, tiered compaction, and zero-IPC shared-memory live reads.

## Security

`talonsearchd` has no built-in authentication and binds `127.0.0.1:7700` by default. Keep it on loopback or a local Unix socket, or front it with `talonsearch/handler` (using `authorize` to enforce per-tenant ACLs) or an authenticated reverse proxy. See [SECURITY.md](SECURITY.md) for reporting vulnerabilities.

## Development

```bash
bun install --frozen-lockfile
bun run check        # Rust fmt/clippy/tests, oxlint, typecheck, shellcheck, benchmark docs, conformance
bun run test:node    # Node-API ESM test
bun run test:sqlite  # SQLite loadable extension tests
bun run bench:full   # Reproducible 200,000-doc benchmark
```

See [CONTRIBUTING.md](CONTRIBUTING.md) and [docs/architecture.md](docs/architecture.md) for workspace layout and storage internals.

## Sponsoring

If TalonSearch is useful to you, consider sponsoring its development:

- [GitHub Sponsors](https://github.com/sponsors/bompus)
- [Ko-fi](https://ko-fi.com/bompus)

## License

MIT — see [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

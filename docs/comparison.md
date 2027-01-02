# How TalonSearch compares to 11 other search engines

This page compares TalonSearch against the 11 other search engines from the [benchmarks](benchmarks.md) on deployment modes, search features, database sync, scale, and licensing.

Every table lists **TalonSearch** first, then the other 11 engines in alphabetical order. Capabilities and versions reflect each project's published documentation as of 2026-12-29, except the grouping, filter, geo and CJK rows added on 2026-12-31, which were checked against each project's documentation that day (TalonSearch against its code). A cell that says "Unverified" was not checked in that pass.

## Where it runs

| Engine                  | In your process               | Browser (no server) | Android on device | SQLite virtual table |
| ----------------------- | ----------------------------- | ------------------- | ----------------- | -------------------- |
| **TalonSearch**         | **TS, Python, PHP, Go, Rust** | **Yes (WASM)**      | **Yes (Kotlin)**  | **Yes**              |
| Apache Solr             | No                            | No                  | No                | No                   |
| Elasticsearch           | No                            | No                  | No                | No                   |
| Manticore Search RT     | No                            | No                  | No                | No                   |
| Meilisearch             | No                            | No                  | No                | No                   |
| ParadeDB pg_search      | Inside PostgreSQL             | No                  | No                | No                   |
| PGroonga                | Inside PostgreSQL             | No                  | No                | No                   |
| PostgreSQL 19 Core      | Inside PostgreSQL             | With PGlite         | No                | No                   |
| Sphinx Search           | No                            | No                  | No                | No                   |
| SQLite FTS5             | C and language bindings       | Yes (WASM)          | Yes               | Built in             |
| TigerData pg_textsearch | Inside PostgreSQL             | With PGlite         | No                | No                   |
| Typesense               | No                            | No                  | No                | No                   |

- **SQLite** ships an [official WebAssembly build](https://sqlite.org/wasm) with FTS5 and is built into Android.
- **PostgreSQL** runs in the browser via [PGlite](https://pglite.dev), which includes `pg_trgm` and a [pg_textsearch extension](https://www.npmjs.com/package/@electric-sql/pglite-pg_textsearch). ParadeDB and PGroonga are not in PGlite's extension set.
- **Groonga** (the engine inside PGroonga) has an experimental WebAssembly build, though PGroonga itself requires PostgreSQL.

## Search and ranking

| Engine                  | Typo tolerance    | Ranked substrings      | Phrases with word forms | Vector / CJK        |
| ----------------------- | ----------------- | ---------------------- | ----------------------- | ------------------- |
| **TalonSearch**         | **Yes**           | **Yes**                | **Yes**                 | **No / Bigrams**    |
| Apache Solr             | Yes               | Equal score            | Yes                     | Yes / Yes           |
| Elasticsearch           | Yes               | Equal score            | Yes                     | Yes / Yes           |
| Manticore Search RT     | With Buddy helper | Yes                    | Yes                     | Yes / Yes           |
| Meilisearch             | Yes               | Experimental, unranked | Partial word forms      | Yes / Yes           |
| ParadeDB pg_search      | Yes               | Unranked               | Yes                     | With pgvector / Yes |
| PGroonga                | Fallback only     | Unranked               | Yes                     | No / Yes            |
| PostgreSQL 19 Core      | Slow (`pg_trgm`)  | Unranked               | Yes                     | With pgvector / Ext |
| Sphinx Search           | No                | Yes                    | Yes                     | No / Config         |
| SQLite FTS5             | No                | Unranked (3+ chars)    | Yes                     | With ext / Trigram  |
| TigerData pg_textsearch | Slow (`pg_trgm`)  | Unranked               | Yes                     | With pgvector / Ext |
| Typesense               | Yes               | Yes                    | No                      | Yes / Yes           |

- **Ranked substrings:** Elasticsearch and Solr match wildcard substrings with a constant score; PostgreSQL, ParadeDB, PGroonga, TigerData, Meilisearch (`CONTAINS`), and SQLite FTS5 return unranked matches. TalonSearch, Manticore, Sphinx, and Typesense score and rank substring matches.
- **Phrases with word forms:** Typesense does not match phrases when stemming is turned on ([typesense#2672](https://github.com/typesense/typesense/issues/2672)). Meilisearch uses prefix/typo similarity rather than a Snowball stemmer (`nurses` matches `nurse` but not `nursing`).
- **Vector and CJK:** TalonSearch has no vector search; it tokenizes contiguous Chinese, Japanese and Korean runs into overlapping two-character bigrams, so a sub-term such as `検索` or `東京` finds compounds such as `検索エンジン` and `東京タワー`, without splitting CJK text into words. PostgreSQL-based engines pair with `pgvector` for semantic search and extensions such as `pg_jieba` or `zhparser` for CJK word splitting (`ParadeDB` includes a CJK tokenizer; `PGroonga` tokenizes CJK natively). SQLite FTS5 handles CJK via its `trigram` tokenizer and vectors via extensions such as `sqlite-vec`.

## Grouping, disjunctive filters, ID filters and geo

Checked on 2026-12-31 against each project's published documentation (TalonSearch against its code and [searching](searching.md)). "Unverified" means the project's documentation was not read for that cell in this pass, not that the feature is absent.

| Engine                  | Grouped hits     | OR of filter branches      | Filter by document ID     | Geo radius filter | Geo distance sort |
| ----------------------- | ---------------- | -------------------------- | ------------------------- | ----------------- | ----------------- |
| **TalonSearch**         | **Yes**          | **Yes**                    | **Yes**                   | **No**            | **No**            |
| Apache Solr             | Unverified       | Unverified                 | Unverified                | Unverified        | Unverified        |
| Elasticsearch           | Yes (`collapse`) | Yes (bool `should`)        | Unverified                | Yes               | Yes               |
| Manticore Search RT     | Unverified       | Unverified                 | Unverified                | Unverified        | Unverified        |
| Meilisearch             | Unverified       | Unverified                 | Unverified                | Yes               | Yes               |
| ParadeDB pg_search      | Unverified       | Unverified                 | Unverified                | Unverified        | Unverified        |
| PGroonga                | Unverified       | Unverified                 | Unverified                | Unverified        | Unverified        |
| PostgreSQL 19 Core      | Unverified       | Unverified                 | Unverified                | Unverified        | Unverified        |
| Sphinx Search           | Unverified       | Unverified                 | Unverified                | Unverified        | Unverified        |
| SQLite FTS5             | Unverified       | Unverified                 | Unverified                | Unverified        | Unverified        |
| TigerData pg_textsearch | Unverified       | Unverified                 | Unverified                | Unverified        | Unverified        |
| Typesense               | Yes (`group_by`) | Yes (`\|\|` across fields) | Yes (`filter_by` on `id`) | Yes               | Yes               |

- **Grouped hits:** TalonSearch `group_by` collapses matches by any `filter`, `number`, `date` or `customer` field and reports the exact number of distinct groups. Elasticsearch `collapse` keeps the top hit per key, with optional inner hits, but its total hit count is the uncollapsed number of documents; the number of distinct groups is not given. Typesense `group_by` with `group_limit` returns hits in nested groups.
- **OR of filter branches:** TalonSearch filters take `any` (OR) and nested `all` (AND) groups in one search. Elasticsearch bool queries combine `filter` (AND) and `should` (OR) clauses. Typesense `filter_by` joins conditions on different fields with `||`.
- **Filter by document ID:** TalonSearch accepts the primary `id` in a filter, including a `not` list, without duplicating IDs into a second field. Typesense filters on its `id` field through `filter_by`.
- **Geo:** Elasticsearch matches geo points within a `geo_distance` and sorts by `_geo_distance`. Typesense filters and sorts on `geopoint` fields by distance. Meilisearch filters with `_geoRadius` and sorts with `_geoPoint`. TalonSearch has no geo field type: store coordinates as numbers and filter them as ranges instead.

## Sync, scale, and multi-tenant

| Engine                  | Built-in DB sync      | Per-tenant isolation         | Multi-node sharding  | Automatic failover       |
| ----------------------- | --------------------- | ---------------------------- | -------------------- | ------------------------ |
| **TalonSearch**         | **PG and MySQL CDC**  | **Customer-scoped BM25**     | **No**               | **DB-fed replicas only** |
| Apache Solr             | No                    | Filter query                 | Yes (SolrCloud)      | Yes                      |
| Elasticsearch           | External connectors   | Filter or doc-level security | Yes                  | Yes                      |
| Manticore Search RT     | Pull / SQL sources    | Filter                       | Yes                  | Yes (Galera)             |
| Meilisearch             | External CDC          | Filter or tenant token       | Enterprise / Cloud   | Enterprise / Cloud       |
| ParadeDB pg_search      | Same PostgreSQL table | Row / SQL `WHERE`            | Single-node Postgres | Via Postgres HA          |
| PGroonga                | Same PostgreSQL table | Row / SQL `WHERE`            | Single-node Postgres | Via Postgres HA          |
| PostgreSQL 19 Core      | Same PostgreSQL table | Row / SQL `WHERE`            | Single-node Postgres | Via Postgres HA          |
| Sphinx Search           | Pull / SQL sources    | Filter                       | Manual distributed   | Manual                   |
| SQLite FTS5             | Same SQLite database  | SQL `WHERE`                  | No                   | No                       |
| TigerData pg_textsearch | Same PostgreSQL table | Row / SQL `WHERE`            | Single-node Postgres | Via Postgres HA          |
| Typesense               | External CDC          | Filter or scoped key         | Yes (Raft)           | Yes (Raft)               |

- **Built-in DB sync:** `talonsearch serve` fills indexes from PostgreSQL, MySQL, or MariaDB and follows logical replication or row-based binlogs directly, including multi-table views and failover across PostgreSQL standbys ([several servers](several-servers.md)). PostgreSQL extensions need no sync at all because they live inside PostgreSQL.
- **Per-tenant isolation:** In TalonSearch, a `customer` field ranks matches using only that customer's documents when filtered and refuses searches that name the field with an empty or missing value (`null`, `undefined`, `NaN`, or `""`), while omitting the field searches all customers ([your fields](fields.md#customers-who-share-an-index)).

## Runtime, clients, and license

| Engine                  | Version                | Runtime               | Official clients                     | License       |
| ----------------------- | ---------------------- | --------------------- | ------------------------------------ | ------------- |
| **TalonSearch**         | **0.2.0**              | **Rust binary / lib** | **TS, Py, PHP, Go, Kotlin (0 deps)** | **MIT**       |
| Apache Solr             | 9.11.0                 | JVM                   | Java + community clients             | Apache-2.0    |
| Elasticsearch           | 9.6.0                  | JVM                   | Many languages                       | ELv2 / AGPL   |
| Manticore Search RT     | 32.1.3                 | C++ daemon            | Many languages + MySQL wire          | GPLv3         |
| Meilisearch             | 1.60.2                 | Rust daemon           | Many languages                       | MIT           |
| ParadeDB pg_search      | 0.28.3 (PG 19.0)       | Postgres ext (Rust)   | Any PostgreSQL driver                | AGPL-3.0      |
| PGroonga                | 4.1.1 / Groonga 16.0.0 | Postgres ext (C/C++)  | Any PostgreSQL driver                | PG / LGPL     |
| PostgreSQL 19 Core      | 19.0                   | PostgreSQL (C)        | Any PostgreSQL driver                | PostgreSQL    |
| Sphinx Search           | 3.9.1                  | C++ daemon            | MySQL wire / API                     | Prop. / GPL   |
| SQLite FTS5             | 3.54.1                 | C library             | Built into most stacks               | Public Domain |
| TigerData pg_textsearch | 1.6.1 (PG 19.0)        | Postgres ext (C)      | Any PostgreSQL driver                | PostgreSQL    |
| Typesense               | 30.2                   | C++ daemon            | Many languages                       | GPLv3         |

## In the browser, measured

Five engines that run in a page without a server, on the same documents and the same six searches. TalonSearch appears twice: as the package, which downloads the documents and indexes them in the page, and as a pre-built `.tsb` bundle, which a deploy-time build makes from the same index (`talonsearch index-site --out`, then `talonsearch bundle`) and the page only opens.

The documents are the [benchmarks](benchmarks.md) corpus (Protocol v2, seed 20261220): 10,000 documents, 662,415 words in titles and bodies, 6,341,284 bytes as one JSON array. Title, code and body are searched; tenant, status and year can filter. The searches return 20 hits: `overtime`; `nurse AND staffing`; `family OR leave`; the phrase `"paid family leave"`; `handbook` filtered to tenant 7, `active`, year 2023 or later; and the typo `reimbursment` at distance 1. TalonSearch is 0.2.0. The runner is [bench/browser/run.ts](../bench/browser/run.ts) in Playwright Chromium 161.0.8219.4 on 2027-01-01, on a fast Linux desktop with other programs running: 3 rounds with the engines rotated and a fresh browser profile each round. A search time is the median of the 3 rounds, each round an in-page Tinybench median (5 warmup, 5 timed runs). Open is the median of 9 next-visit opens, each in a fresh browser (files may come from its cache). Memory is the median of 6 samples of the browser processes' shared memory growth, read on Linux. TalonSearch and SQLite search in a web worker, MiniSearch and Orama on the main thread, as each is normally used. Every run is in [bench/results/browser-compare.json](../bench/results/browser-compare.json); the range tables after the search table give the least and most of each median.

Download size is what a first visitor receives, Brotli-compressed. Runtime is the engine files the page loads; the bench harness file that loads each arm is not counted. Payload is the index download: the documents JSON for the TalonSearch package, the `.tsb` bundle, the serialized index for MiniSearch and Orama, and the serialized database for SQLite (rebuilt in memory from the same rows, because an OPFS SAH pool database cannot be serialized in place). MiniSearch, Orama and SQLite could instead download the documents and build on the first visit; their build times are the Fill column below.

| Engine                        | Runtime ↓ (KiB) | Payload ↓ (KiB) | Total ↓ (KiB) |
| ----------------------------- | --------------: | --------------: | ------------: |
| **TalonSearch**               |             531 |             196 |           727 |
| **TalonSearch bundle (.tsb)** |             583 |            1128 |          1711 |
| MiniSearch 7.3.0              |               6 |             506 |           512 |
| Orama 3.1.18                  |              19 |            1146 |          1165 |
| SQLite FTS5 (WASM 3.55.0)     |             419 |            1081 |          1501 |

Open is the next visit, until a first search answers. Fill is the first visit, until the documents can be found and are kept; the bundle has none, because it was built before the page loaded. Memory is the browser processes' extra shared memory with the index open and searched.

| Engine                        | Open ↓ (ms) | Fill ↓ (ms) | Memory ↓ (MiB) |
| ----------------------------- | ----------: | ----------: | -------------: |
| **TalonSearch**               |         106 |         108 |          103.3 |
| **TalonSearch bundle (.tsb)** |          25 |           — |           50.3 |
| SQLite FTS5 (WASM 3.55.0)     |          53 |         168 |           56.1 |
| MiniSearch 7.3.0              |          84 |         293 |          119.2 |
| Orama 3.1.18                  |         271 |         608 |          312.0 |

Search medians, one search at a time, including the way to a worker and back where there is one. `—` is a search kind the engine does not offer: MiniSearch and Orama have no phrase search in these arms, SQLite FTS5 has no typo tolerance.

| Engine                        | Word ↓ (ms) | Both words ↓ (ms) | Either word ↓ (ms) | Phrase ↓ (ms) | Filtered ↓ (ms) | Typo ↓ (ms) |
| ----------------------------- | ----------: | ----------------: | -----------------: | ------------: | --------------: | ----------: |
| **TalonSearch**               |        0.03 |              0.05 |               0.10 |          0.06 |            0.03 |        0.07 |
| **TalonSearch bundle (.tsb)** |        0.02 |              0.04 |               0.04 |          0.05 |            0.02 |        0.02 |
| MiniSearch 7.3.0              |        0.26 |              0.31 |               0.98 |             — |            0.37 |        0.32 |
| Orama 3.1.18                  |        0.36 |              1.08 |               1.29 |             — |            0.50 |        0.65 |
| SQLite FTS5 (WASM 3.55.0)     |        0.48 |              0.38 |               0.89 |          0.71 |            0.42 |           — |

Total matches per search, every engine counted the same way. All five agree everywhere except Orama's both-words search: Orama also matches the exact word `staff` for `staffing` (39 documents), so its count and its time there cover more matches. Which 20 documents rank first differs by engine and is not compared.

| Engine                        | Word | Both words | Either word | Phrase | Filtered | Typo |
| ----------------------------- | ---: | ---------: | ----------: | -----: | -------: | ---: |
| **TalonSearch**               | 1188 |        613 |        2339 |   1144 |       50 | 1220 |
| **TalonSearch bundle (.tsb)** | 1188 |        613 |        2339 |   1144 |       50 | 1220 |
| MiniSearch 7.3.0              | 1188 |        613 |        2339 |      — |       50 | 1220 |
| Orama 3.1.18                  | 1188 |        652 |        2339 |      — |       50 | 1220 |
| SQLite FTS5 (WASM 3.55.0)     | 1188 |        613 |        2339 |   1144 |       50 |    — |

Ranges for the tables above: least to most of the 9 opens, 3 fills and 6 memory samples, and of the 3 search medians.

| Engine                        | Open (ms)      | Fill (ms)  | Memory (MiB)   |
| ----------------------------- | -------------- | ---------- | -------------- |
| **TalonSearch**               | 99.5 to 108.8  | 106 to 109 | 101.1 to 104.3 |
| **TalonSearch bundle (.tsb)** | 23.0 to 27.1   | —          | 48.8 to 53.3   |
| MiniSearch 7.3.0              | 77.2 to 88.3   | 288 to 313 | 118.7 to 120.4 |
| Orama 3.1.18                  | 267.5 to 279.5 | 607 to 610 | 310.0 to 312.9 |
| SQLite FTS5 (WASM 3.55.0)     | 49.9 to 53.9   | 158 to 170 | 56.1 to 56.7   |

| Engine                        | Word (ms)      | Both words (ms) | Either word (ms) | Phrase (ms)    | Filtered (ms)  | Typo (ms)      |
| ----------------------------- | -------------- | --------------- | ---------------- | -------------- | -------------- | -------------- |
| **TalonSearch**               | 0.030 to 0.035 | 0.050 to 0.050  | 0.100 to 0.100   | 0.055 to 0.060 | 0.030 to 0.030 | 0.070 to 0.070 |
| **TalonSearch bundle (.tsb)** | 0.020 to 0.020 | 0.035 to 0.035  | 0.035 to 0.050   | 0.045 to 0.050 | 0.020 to 0.025 | 0.020 to 0.025 |
| MiniSearch 7.3.0              | 0.255 to 0.260 | 0.305 to 0.315  | 0.980 to 0.995   | —              | 0.370 to 0.375 | 0.320 to 0.325 |
| Orama 3.1.18                  | 0.355 to 0.360 | 1.080 to 1.100  | 1.265 to 1.305   | —              | 0.500 to 0.510 | 0.650 to 0.655 |
| SQLite FTS5 (WASM 3.55.0)     | 0.440 to 0.525 | 0.380 to 0.400  | 0.890 to 1.025   | 0.700 to 0.820 | 0.400 to 0.505 | —              |

The other engines above cannot be timed here. Apache Solr, Elasticsearch, Manticore Search RT, Meilisearch, ParadeDB pg_search, PGroonga, Sphinx Search and Typesense each need a server process, or PostgreSQL, and have no build that runs in a page. PostgreSQL 19 Core and TigerData pg_textsearch run in a page only as PGlite, a complete PostgreSQL compiled to WebAssembly; that times a whole database server, not a search library, so it is not in these tables. Groonga, the engine inside PGroonga, has an experimental WebAssembly build, but PGroonga itself still requires PostgreSQL.

## When to pick something else

TalonSearch is built for fast, low-memory lexical search on one machine (up to 10,000,000+ documents), inside an app, in the browser, on Android, or synced from PostgreSQL or MySQL. Pick another engine when you need:

- **One index sharded across multiple servers, or automatic failover for API-written data:** Elasticsearch, Apache Solr, Typesense, or Manticore Search.
- **Vector or hybrid semantic search:** Elasticsearch, Apache Solr, Meilisearch, Typesense, Manticore Search, or PostgreSQL with `pgvector` + ParadeDB or TigerData.
- **Chinese, Japanese, or Korean word splitting:** Meilisearch, PGroonga, Elasticsearch, Apache Solr, Typesense, ParadeDB, or SQLite FTS5 with its `trigram` tokenizer. TalonSearch finds CJK sub-terms as overlapping character bigrams; pick a segmenting engine when word boundaries matter.
- **Geo radius filtering or sorting by distance:** Elasticsearch, Typesense, or Meilisearch. TalonSearch has no geo field type.
- **Zero extra processes in a PostgreSQL-only stack:** ParadeDB `pg_search`, TigerData `pg_textsearch`, PGroonga, or PostgreSQL Core `tsvector`.

For measured build time, disk usage, server memory, and query speed across all 12 engines at 200K, 1M, and 10M documents, see [Benchmarks](benchmarks.md).

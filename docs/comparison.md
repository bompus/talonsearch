# How TalonSearch compares to 11 other search engines

This page compares TalonSearch against the 11 other search engines from the [benchmarks](benchmarks.md) on deployment modes, search features, database sync, scale, and licensing.

Every table lists **TalonSearch** first, then the other 11 engines in alphabetical order. Capabilities and versions reflect each project's published documentation as of 2026-12-29.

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
| **TalonSearch**         | **Yes**           | **Yes**                | **Yes**                 | **No / No**         |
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
- **Vector and CJK:** PostgreSQL-based engines pair with `pgvector` for semantic search and extensions such as `pg_jieba` or `zhparser` for CJK word splitting (`ParadeDB` includes a CJK tokenizer; `PGroonga` tokenizes CJK natively). SQLite FTS5 handles CJK via its `trigram` tokenizer and vectors via extensions such as `sqlite-vec`.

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
| **TalonSearch**         | **0.1.1**              | **Rust binary / lib** | **TS, Py, PHP, Go, Kotlin (0 deps)** | **MIT**       |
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

## When to pick something else

TalonSearch is built for fast, low-memory lexical search on one machine (up to 10,000,000+ documents), inside an app, in the browser, on Android, or synced from PostgreSQL or MySQL. Pick another engine when you need:

- **One index sharded across multiple servers, or automatic failover for API-written data:** Elasticsearch, Apache Solr, Typesense, or Manticore Search.
- **Vector or hybrid semantic search:** Elasticsearch, Apache Solr, Meilisearch, Typesense, Manticore Search, or PostgreSQL with `pgvector` + ParadeDB or TigerData.
- **Chinese, Japanese, or Korean word splitting:** Meilisearch, PGroonga, Elasticsearch, Apache Solr, Typesense, ParadeDB, or SQLite FTS5 with its `trigram` tokenizer.
- **Zero extra processes in a PostgreSQL-only stack:** ParadeDB `pg_search`, TigerData `pg_textsearch`, PGroonga, or PostgreSQL Core `tsvector`.

For measured build time, disk usage, server memory, and query speed across all 12 engines at 200K, 1M, and 10M documents, see [Benchmarks](benchmarks.md).

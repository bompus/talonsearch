# TalonSearch Benchmarks

The same 200,000 documents in 12 engines, then TalonSearch alone up to 10 million. TalonSearch is green.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="scorecard-dark.svg">
  <img alt="Four bar charts of index size, server memory, build time and common-word search latency for 12 engines" src="scorecard-light.svg" width="100%">
</picture>

Every kind of search, and where an engine has none:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="queries-dark.svg">
  <img alt="Grid of median times for 10 kinds of search in 12 engines; TalonSearch does all ten in under 0.1 ms" src="queries-light.svg" width="100%">
</picture>

As the index grows:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="scaling-dark.svg">
  <img alt="Four line charts of search time, build time, index size and server memory from 200,000 to 10 million documents" src="scaling-light.svg" width="100%">
</picture>

Every number behind the charts is in the tables below.

## How this was measured

All charts and headline numbers in `README.md` and this document are generated from `bench/results/shootout-200k.json`, `bench/results/scaling-10m.json`, and `bench/results/latest.json` via `bun run bench:charts` and verified by `bun bench/check-benchmarked.mjs`.

All three benchmark sets use the **exact same deterministic Protocol v2 corpus generator** (`bench/corpus.ts`, seed `20261220`, `~666 B/doc`, `127.17 MB` / `121.28 MiB` at 200,000 documents) and identical Q1–Q10 queries so 200K numbers align end to end.

## 12-Engine Shootout (200,000 docs, isolated Protocol v2)

Measured on the frozen 200,000-document JSONL corpus (`127.17 MB` / `121.28 MiB`, seed `20261220`), 3 alternating isolated rounds per engine on native Linux x86_64 (24 vCPUs, NVMe). All values are 3-round medians.

- **Reproducibility disclosure:** The multi-engine competitor harness (which builds and orchestrates the 11 external search servers and PostgreSQL extensions) lives outside this repository; only its resulting `bench/results/shootout-200k.json` data file is committed here. TalonSearch's own 200K (`bun run bench:full`) and 200K–10M scaling (`bun bench/scaling.ts`) benchmarks run directly from this repository on the exact same corpus generator.
- **How each engine was called:**
  - **In-process:** TalonSearch Embedded (`bun:ffi`), SQLite FTS5 (`bun:sqlite`).
  - **Local HTTP / UDS:** TalonSearch Daemon (HTTP/1.1 Unix socket), Elasticsearch `9.6.0` (HTTP loopback, `-Xms512m -Xmx1g`, single shard, `refresh_interval=-1` during bulk ingest), Apache Solr `9.11.0` (HTTP loopback, `-m 1g`, `queryResultCache` disabled while retaining `filterCache` and `documentCache`), Meilisearch `1.60.2` (HTTP loopback), Typesense `30.2` (HTTP loopback).
  - **Database / Sphinx wire protocol over loopback:** ParadeDB pg_search `0.28.3`, TigerData pg_textsearch `1.6.1` + `pg_trgm`, PostgreSQL 19 Core (`tsvector` + `pg_trgm`), PGroonga `4.1.1` (PostgreSQL wire protocol), Manticore Search RT `32.1.3` and Sphinx Search `3.9.1` (SphinxQL / MySQL protocol).
  - When comparing server engines over a socket, compare against the **TalonSearch (server)** column rather than the in-process one.

### Build, disk, and steady RAM

TalonSearch first, then by build time, fastest first. TalonSearch is measured as a server; in process it uses 52.2 MB of memory with the same index and build time.

<!-- build:start -->

| Engine                  | Version                   | License       | Query types | Build (s) ↓ | Index on disk (MB) ↓ | Server memory (MB) ↓ |
| ----------------------- | ------------------------- | ------------- | :---------: | ----------: | -------------------: | -------------------: |
| **TalonSearch**         | **0.1.0 (segment-v2.2)**  | **MIT**       |  **10/10**  |    **0.24** |            **32.99** |             **33.4** |
| Elasticsearch           | 9.6.0 (-Xms512m -Xmx1g)   | ELv2/AGPL     |    10/10    |        1.50 |                47.15 |               1488.0 |
| ParadeDB pg_search      | 0.28.3 (PG 19.0)          | AGPL-3.0      |    10/10    |        1.65 |                44.49 |                780.0 |
| Meilisearch             | 1.60.2                    | MIT           |    9/10     |        2.35 |               348.64 |                723.4 |
| Sphinx Search           | 3.9.1 (plain + RT Q10)    | Prop./GPL     |    9/10     |        2.68 |               209.53 |                318.0 |
| SQLite FTS5             | 3.54.1 (bun:sqlite)       | Public Domain |    9/10     |        2.71 |               118.71 |                522.5 |
| Apache Solr             | 9.11.0 (-m 1g, uncached)  | Apache-2.0    |    10/10    |        4.35 |                44.71 |               1567.1 |
| TigerData pg_textsearch | 1.6.1 + pg_trgm (PG 19.0) | PostgreSQL    |    9/10     |        5.26 |                90.08 |                592.0 |
| PGroonga                | 4.1.1 / Groonga 16.0.0    | PG/LGPL       |    9/10     |        8.26 |               476.67 |                618.7 |
| Manticore Search RT     | 32.1.3                    | GPLv3         |    9/10     |        8.46 |               148.97 |                445.0 |
| PostgreSQL 19 Core      | 19.0 (tsvector + pg_trgm) | PostgreSQL    |    10/10    |        8.76 |                76.73 |                979.5 |
| Typesense               | 30.2                      | GPLv3         |    9/10     |       14.46 |               266.32 |                587.8 |

<!-- build:end -->

### All 10 query archetypes (median)

The numbers of the second chart. TalonSearch first, then alphabetical. The fastest time in each row is bold.

<details>
<summary>All 10 queries in 13 columns</summary>

<!-- latency:start -->

| Query (ms, ↓)                          | **TalonSearch (in process)** | **TalonSearch (server)** | Apache Solr | Elasticsearch | Manticore Search RT | Meilisearch | ParadeDB pg_search | PGroonga | PostgreSQL 19 Core | Sphinx Search | SQLite FTS5 | TigerData pg_textsearch | Typesense |
| -------------------------------------- | ---------------------------: | -----------------------: | ----------: | ------------: | ------------------: | ----------: | -----------------: | -------: | -----------------: | ------------: | ----------: | ----------------------: | --------: |
| **Q1** Common (`overtime`)             |                    **0.001** |                    0.008 |        2.03 |          2.54 |                0.27 |        0.64 |               0.71 |    16.92 |              15.46 |          1.54 |        5.92 |                    0.18 |      5.39 |
| **Q2** Stem (`nurses`, 41,807 hits)    |                    **0.002** |                    0.010 |        2.37 |          2.30 |                0.31 |        0.72 |               0.91 |    20.39 |              35.28 |          2.00 |       10.23 |                    0.28 |      7.18 |
| **Q3** Boolean OR (`family \| leave`)  |                    **0.011** |                    0.018 |        7.58 |          4.45 |                0.43 |        1.13 |               0.97 |    22.48 |              50.51 |         10.97 |       13.13 |                    0.78 |     32.95 |
| **Q4** Phrase (`"paid family leave"`)  |                    **0.014** |                    0.021 |        3.54 |          2.67 |                1.95 |        0.99 |               1.75 |    18.17 |              61.61 |         17.28 |        9.06 |                     N/A |       N/A |
| **Q5** Infix (`*ueen*`, 488 hits)      |                    **0.003** |                    0.010 |        3.94 |          3.14 |                0.19 |         N/A |               1.42 |     0.68 |              0.053 |         0.075 |       0.003 |                   0.053 |      3.10 |
| **Q6** Rare (`subpoena`, 393 hits)     |                    **0.001** |                    0.008 |        0.50 |          1.14 |                0.18 |        0.72 |               0.20 |     0.32 |               0.20 |         0.080 |        0.11 |                   0.031 |      1.86 |
| **Q7** ACL (`handbook` + 3 filters)    |                    **0.003** |                    0.011 |        1.10 |          2.86 |                0.28 |        1.02 |               1.09 |     4.18 |               2.98 |          2.33 |       22.91 |                    1.99 |      9.28 |
| **Q8** Fuzzy (`reimbursment~1`)        |                    **0.004** |                    0.011 |        0.81 |          1.71 |                 N/A |        0.66 |               0.68 |      N/A |             149.16 |           N/A |         N/A |                  146.38 |      7.10 |
| **Q9** Snippet (`"registered nurse"`)  |                    **0.027** |                    0.034 |        4.50 |          3.70 |                1.76 |        2.08 |               0.72 |   117.14 |              42.52 |          9.07 |        8.40 |                    1.04 |      8.56 |
| **Q10** Live freshness (write + query) |                    **0.006** |                    0.035 |        6.99 |          7.56 |                0.39 |       34.30 |               0.89 |     3.55 |               0.27 |          0.17 |        0.19 |                    0.30 |      1.32 |

<!-- latency:end -->

</details>

TalonSearch in process is fastest on **all 10** queries.

- **Substring search is close.** SQLite FTS5 takes 0.0033 ms to return any 20 matches. TalonSearch takes 0.0029 ms to rank and count all 488 and return the best 20, or 0.010 ms as a server. Asked to rank and count as well, SQLite takes 0.19 ms.
- **Measured later:** TalonSearch's Q1-Q9 times and SQLite's Q5 time come from 5 alternating rounds on 2026-12-21, with the same corpus and timer, after TalonSearch's searches were made faster. Both Q5 times held with the two engines on the same fast core of a processor that mixes fast and slow ones (15 rounds each, ranges of 0.00293 to 0.00299 ms and 0.00328 to 0.00333 ms). The other times are from the original 3 rounds.

### What each engine can do

TalonSearch first, then alphabetical.

<!-- engines:start -->

| Engine                  | License       | Query types | Gaps                                                    | Finds a new document in |
| ----------------------- | ------------- | :---------: | ------------------------------------------------------- | ----------------------: |
| **TalonSearch**         | **MIT**       |  **10/10**  | **None**                                                |            **0.035 ms** |
| Apache Solr             | Apache-2.0    |    10/10    | None                                                    |                 6.99 ms |
| Elasticsearch           | ELv2/AGPL     |    10/10    | None                                                    |                 7.56 ms |
| Manticore Search RT     | GPLv3         |    9/10     | Typo matching needs its Buddy helper                    |                 0.39 ms |
| Meilisearch             | MIT           |    9/10     | No substring search                                     |                34.30 ms |
| ParadeDB pg_search      | AGPL-3.0      |    10/10    | Ties can change order between runs                      |                 0.89 ms |
| PGroonga                | PG/LGPL       |    9/10     | No typo matching                                        |                 3.55 ms |
| PostgreSQL 19 Core      | PostgreSQL    |    10/10    | Slow typo matching; ties can change order between runs  |                 0.27 ms |
| Sphinx Search           | Prop./GPL     |    9/10     | No typo matching; live updates need a second index type |                 0.17 ms |
| SQLite FTS5             | Public Domain |    9/10     | No typo matching; filters run after the search          |                 0.19 ms |
| TigerData pg_textsearch | PostgreSQL    |    9/10     | No phrases; slow typo matching                          |                 0.30 ms |
| Typesense               | GPLv3         |    9/10     | No phrases with word forms                              |                 1.32 ms |

<!-- engines:end -->

## Multi-million-document scaling (200K → 10M docs)

Measured directly with `bun bench/scaling.ts` on the exact same Protocol v2 corpus generator (`~666 B/doc`, seed `20261220`, 12 build threads, `256 MiB` bounded-RAM waves, [bench/results/scaling-10m.json](../bench/results/scaling-10m.json)). Each size is built 3 times and searched in 5 fresh processes and 5 fresh servers, and the table has the medians.

Server memory is read with the index files out of the system's cache at the start, so it counts the server's own memory and the parts of the index the searches read. With the files already cached, the system can count over 100 MB more of them at 10,000,000 documents, and take them back whenever it needs the memory.

The 200,000-document row differs slightly from the 12-engine run above (33.87 MiB and 27.3 MB of memory, against 32.99 MB and 33.4 MB), because that run used an earlier dictionary format and read memory with the files cached. The searches also differ a little: these run on any processor core, fast or slow.

<!-- scaling:start -->

| Documents | Raw JSON (MiB) | Build (s) | Documents per second | Index on disk (MiB) | Server memory (MB) | Common word (ms) | Boolean OR (ms) | Phrase (ms) | Substring (ms) | Filtered (ms) | Write, then find (ms) |
| --------: | -------------: | --------: | -------------------: | ------------------: | -----------------: | ---------------: | --------------: | ----------: | -------------: | ------------: | --------------------: |
| 200K docs |         121.28 |      0.25 |              793,651 |               33.87 |               27.3 |            0.002 |           0.017 |       0.021 |          0.004 |         0.005 |                 0.010 |
|   1M docs |         606.82 |      1.18 |              848,896 |              169.33 |               33.4 |            0.025 |           0.046 |       0.060 |          0.031 |         0.027 |                 0.007 |
| 2.5M docs |       1,520.08 |      2.94 |              851,209 |              423.78 |               99.4 |            0.031 |           0.047 |       0.069 |          0.079 |         0.057 |                 0.011 |
|   5M docs |       3,042.17 |      5.97 |              837,802 |              848.06 |              151.2 |            0.044 |           0.065 |       0.091 |           0.10 |         0.068 |                 0.012 |
|  10M docs |       6,086.34 |     12.15 |              822,910 |            1,696.62 |              252.7 |            0.069 |           0.085 |        0.11 |           0.15 |         0.083 |                 0.011 |

<!-- scaling:end -->

The searches above ran in process. At 10,000,000 documents, the server answers a common word in 0.077 ms, a Boolean OR in 0.13 ms, a phrase in 0.15 ms, a filtered search in 0.094 ms, and 20 highlighted snippets in 0.13 ms. Fetching one document takes 0.002 ms or less in process at every size, and writing one and finding it 0.007 to 0.012 ms.

## Self-contained repository benchmark

Run on your own machine in a few seconds (`bench/results/latest.json`, **0.25 s** build, **33.87 MB** disk on the same 200,000-doc Protocol v2 corpus):

```sh
cargo build --release -p talonsearch-ffi -p talonsearchd
bun run bench:full    # 200k Protocol v2 corpus (121.28 MiB / 127.17 MB JSONL)
bun run bench:charts  # regenerate all dual-theme SVGs
```

In this run, a common word takes 0.001 ms in process, a Boolean OR 0.012 ms, a phrase 0.015 ms and 20 highlighted snippets 0.029 ms. A common word over a Unix socket takes 0.009 ms.

## Notes & limits

- **Storage & execution details:** See [docs/architecture.md](architecture.md) for the `segment-v2.2` / `dict.zst` v7 layout, disk breakdown, and memory architecture.
- **Q3 ranking note:** TalonSearch's Q3 Boolean OR latency includes its default `3×` title-weighted proximity boost via exact title-first Block-Max WAND.
- **Limits:** Synthetic English corpora do not replace domain-specific relevance testing or CJK tokenization (18 Snowball stemmers are built in). Contiguous-range ACL pushdown depends on the clustering prefix `(tenant_id, status, year DESC, id)`; filters off that prefix fall back automatically to cached Roaring bitmaps.

# TalonSearch Benchmarks

All charts and headline numbers in `README.md` and this document are generated from `bench/results/shootout-200k.json`, `bench/results/scaling-10m.json`, and `bench/results/latest.json` via `bun run bench:charts` and verified by `bun bench/check-benchmarked.mjs`.

All three benchmark sets use the **exact same deterministic Protocol v2 corpus generator** (`bench/corpus.ts`, seed `20261220`, `~666 B/doc`, `127.17 MB` / `121.28 MiB` at 200,000 documents) and identical Q1–Q10 queries so 200K numbers align end to end.

## 12-Engine Shootout (200,000 docs, isolated Protocol v2)

Measured on the frozen 200,000-document JSONL corpus (`127.17 MB` / `121.28 MiB`, seed `20261220`), 3 alternating isolated rounds per engine on native Linux x86_64 (24 vCPUs, NVMe). All values are 3-round medians.

- **Reproducibility disclosure:** The multi-engine competitor harness (which builds and orchestrates the 11 external search servers and PostgreSQL extensions) lives outside this repository; only its resulting `bench/results/shootout-200k.json` data file is committed here. TalonSearch's own 200K (`bun run bench:full`) and 200K–10M scaling (`bun bench/scaling.ts`) benchmarks run directly from this repository on the exact same corpus generator.
- **How each engine was called:**
  - **In-process:** TalonSearch Embedded (`bun:ffi`), SQLite FTS5 (`bun:sqlite`).
  - **Local HTTP / UDS:** TalonSearch Daemon (HTTP/1.1 Unix socket), Elasticsearch `9.6.0` (HTTP loopback, `-Xms512m -Xmx1g`, single shard, `refresh_interval=-1` during bulk ingest), Apache Solr `9.11.0` (HTTP loopback, `-m 1g`, `queryResultCache` disabled while retaining `filterCache` and `documentCache`), Meilisearch `1.60.2` (HTTP loopback), Typesense `30.2` (HTTP loopback).
  - **Database / Sphinx wire protocol over loopback:** ParadeDB `pg_search 0.28.3`, TigerData `pg_textsearch 1.6.1` + `pg_trgm`, PostgreSQL `19.0` core (`tsvector` + `pg_trgm`), PGroonga `4.1.1` (PostgreSQL wire protocol), Manticore Search `32.1.3` RT and Sphinx `3.9.1` (SphinxQL / MySQL protocol).
  - When comparing server engines over a socket, compare against the **TalonSearch (Daemon)** row rather than the in-process Embedded row.

### Build, disk, and steady RAM

Sorted by build time, fastest first.

| Engine                           | License       |   Caps    | Build (s) | Index disk (MB) | Steady RSS (MB) |
| -------------------------------- | ------------- | :-------: | --------: | --------------: | --------------: |
| **TalonSearch 0.1.0 (Daemon)**   | **MIT**       | **10/10** | **0.242** |       **32.99** |        **33.4** |
| **TalonSearch 0.1.0 (Embedded)** | **MIT**       | **10/10** | **0.242** |       **32.99** |            52.2 |
| Elasticsearch `9.6.0`            | ELv2/AGPL     |   10/10   |     1.497 |           47.15 |         1,488.0 |
| ParadeDB `pg_search 0.28.3`      | AGPL-3.0      |   10/10   |     1.648 |           44.49 |           780.0 |
| Meilisearch `1.60.2`             | MIT           |   9/10    |     2.349 |          348.64 |           723.4 |
| Sphinx `3.9.1`                   | Prop./GPL     |   9/10    |     2.678 |          209.53 |           318.0 |
| SQLite `3.54.1` FTS5             | Public Domain |   9/10    |     2.710 |          118.71 |           522.5 |
| Apache Solr `9.11.0`             | Apache-2.0    |   10/10   |     4.353 |           44.71 |         1,567.1 |
| TigerData `pg_textsearch 1.6.1`  | PostgreSQL    |   9/10    |     5.257 |           90.08 |           592.0 |
| PGroonga `4.1.1`                 | PG/LGPL       |   9/10    |     8.260 |          476.67 |           618.7 |
| Manticore Search `32.1.3` RT     | GPLv3         |   9/10    |     8.460 |          148.97 |           445.0 |
| PostgreSQL `19.0` core           | PostgreSQL    |   10/10   |     8.764 |           76.73 |           979.5 |
| Typesense `30.2`                 | GPLv3         |   9/10    |    14.464 |          266.32 |           587.8 |

### All 10 query archetypes (p50 ms)

TalonSearch first, then alphabetical. The fastest time in each row is bold.

<!-- latency:start -->

| Query ↓                                | **TalonSearch (in process)** | **TalonSearch (server)** | Apache Solr | Elasticsearch | Manticore Search RT | Meilisearch | ParadeDB pg_search | PGroonga | PostgreSQL 19 Core | Sphinx Search | SQLite FTS5 | TigerData pg_textsearch | Typesense |
| -------------------------------------- | ---------------------------: | -----------------------: | ----------: | ------------: | ------------------: | ----------: | -----------------: | -------: | -----------------: | ------------: | ----------: | ----------------------: | --------: |
| **Q1** Common (`overtime`)             |                   **0.0022** |                   0.0084 |       2.034 |         2.535 |               0.273 |       0.639 |              0.707 |   16.917 |              15.46 |         1.539 |       5.924 |                   0.184 |     5.386 |
| **Q2** Stem (`nurses`, 41,807 hits)    |                   **0.0039** |                   0.0091 |       2.368 |         2.301 |               0.307 |       0.722 |              0.906 |   20.391 |             35.285 |         1.998 |      10.228 |                   0.284 |     7.176 |
| **Q3** Boolean OR (`family \| leave`)  |                   **0.0161** |                   0.0185 |       7.585 |          4.45 |               0.427 |       1.134 |               0.97 |   22.484 |             50.514 |        10.966 |      13.134 |                   0.783 |     32.95 |
| **Q4** Phrase (`"paid family leave"`)  |                   **0.0199** |                   0.0221 |       3.544 |         2.671 |               1.953 |       0.993 |              1.748 |   18.166 |             61.606 |        17.283 |       9.056 |                     N/A |       N/A |
| **Q5** Infix (`*ueen*`, 488 hits)      |                       0.0079 |                   0.0121 |       3.944 |         3.139 |               0.187 |         N/A |              1.415 |    0.684 |              0.053 |         0.075 |   **0.003** |                   0.053 |     3.096 |
| **Q6** Rare (`subpoena`, 393 hits)     |                   **0.0017** |                   0.0079 |       0.504 |         1.135 |               0.184 |       0.725 |              0.203 |    0.323 |              0.199 |          0.08 |       0.111 |                   0.031 |     1.856 |
| **Q7** ACL (`handbook` + 3 filters)    |                   **0.0053** |                   0.0109 |       1.097 |         2.859 |               0.281 |       1.025 |              1.088 |    4.176 |              2.975 |         2.333 |      22.906 |                   1.985 |     9.276 |
| **Q8** Fuzzy (`reimbursment~1`)        |                   **0.0053** |                   0.0109 |       0.815 |         1.714 |                 N/A |       0.655 |              0.677 |      N/A |            149.158 |           N/A |         N/A |                 146.377 |     7.104 |
| **Q9** Snippet (`"registered nurse"`)  |                   **0.0387** |                   0.0447 |       4.501 |         3.704 |               1.756 |        2.08 |              0.717 |  117.138 |             42.519 |         9.066 |       8.397 |                   1.045 |     8.564 |
| **Q10** Live freshness (write + query) |                   **0.0056** |                   0.0347 |       6.991 |          7.56 |               0.385 |      34.304 |              0.885 |    3.549 |              0.265 |          0.17 |       0.187 |                   0.297 |     1.319 |

<!-- latency:end -->

TalonSearch is fastest on **9 of 10** queries; SQLite FTS5 wins Q5 substring search (`0.003 ms` vs `0.0079 ms` embedded / `0.0121 ms` daemon).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="scorecard-dark.svg">
  <img alt="Four bar charts of index size, server memory, build time and common-word search latency for 12 engines" src="scorecard-light.svg" width="100%">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="compare-latency-dark.svg">
  <img alt="Comparison matrix of median query latency across 6 workloads" src="compare-latency-light.svg" width="760">
</picture>

## Multi-million-document scaling (200K → 10M docs)

Measured directly with `bun bench/scaling.ts` on the exact same Protocol v2 corpus generator (`~666 B/doc`, seed `20261220`, 12 build threads, `256 MiB` bounded-RAM waves, [bench/results/scaling-10m.json](../bench/results/scaling-10m.json)).

Note on 200K disk and RSS: the scaling sweep and self-contained benchmark below run on current `v7` lazy-dictionary segments (`33.87 MiB` disk, `29.2 MB` steady daemon RSS) versus `32.99 MB` / `33.4 MB` in the earlier v6 12-engine shootout run; query latencies match (`Q1=2.2 µs`, `Q2=3.9 µs`, `Q3=16.1 µs`, `Q4=19.9 µs`, `Q5=7.9 µs`, `Q6=1.7 µs`).

|    Docs |       Raw JSONL |   Segs | Build (s) | Throughput |      Index Disk | Bytes/Doc |   Daemon RSS |   Q1 Common |    Q4 Phrase |  Q3 Bool OR |      Q7 ACL |     Q5 Infix |   `getDoc` |   Q10 Live |
| ------: | --------------: | -----: | --------: | ---------: | --------------: | --------: | -----------: | ----------: | -----------: | ----------: | ----------: | -----------: | ---------: | ---------: |
|    200K |       121.3 MiB |      1 |      0.27 |     755k/s |        33.9 MiB |     178 B |      29.2 MB |      2.2 µs |      19.9 µs |     16.1 µs |      6.0 µs |       7.9 µs |     1.7 µs |     9.0 µs |
|      1M |       606.8 MiB |      3 |      1.21 |     826k/s |       169.3 MiB |     178 B |      54.6 MB |     25.5 µs |      55.1 µs |     46.2 µs |     26.4 µs |      52.7 µs |     1.1 µs |     5.5 µs |
|    2.5M |     1,520.1 MiB |      6 |      3.10 |     806k/s |       423.8 MiB |     178 B |     130.8 MB |     30.4 µs |      63.7 µs |     45.7 µs |     56.6 µs |     145.6 µs |     1.4 µs |     8.7 µs |
|      5M |     3,042.2 MiB |     12 |      6.44 |     776k/s |       848.1 MiB |     178 B |     119.7 MB |     42.7 µs |      82.3 µs |     67.2 µs |     59.6 µs |     112.6 µs |     1.4 µs |     9.1 µs |
| **10M** | **6,086.3 MiB** | **24** | **13.66** | **732k/s** | **1,696.6 MiB** | **178 B** | **162.8 MB** | **51.5 µs** | **104.3 µs** | **86.9 µs** | **82.1 µs** | **156.2 µs** | **1.1 µs** | **9.3 µs** |

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="scaling-dark.svg">
  <img alt="Scaling matrix for TalonSearch from 200,000 to 10,000,000 documents" src="scaling-light.svg" width="760">
</picture>

At 10M documents (24 segments), daemon HTTP/UDS medians stay at `60.7 µs` (Q1 common), `115.4 µs` (Q3 OR), `129.6 µs` (Q4 phrase), `95.0 µs` (Q7 ACL), and `148.9 µs` (Q9 20 snippets), while random `getDoc` (`1.1 µs`) and live write-to-search freshness (`9.3 µs`) stay flat across 50× growth.

## Self-contained repository benchmark

Run on your own machine in a few seconds (`bench/results/latest.json`, **0.25 s** build, **33.87 MB** disk on the same 200,000-doc Protocol v2 corpus):

```sh
cargo build --release -p talonsearch-ffi -p talonsearchd
bun run bench:full    # 200k Protocol v2 corpus (121.28 MiB / 127.17 MB JSONL)
bun run bench:charts  # regenerate all dual-theme SVGs
```

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="speed-dark.svg">
  <img alt="Bar chart comparing TalonSearch transport p50 latency across native FFI, hybrid live reader, and HTTP Unix socket" src="speed-light.svg" width="760">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="queries-dark.svg">
  <img alt="Bar chart of TalonSearch native FFI p50 latency across all nine query archetypes" src="queries-light.svg" width="760">
</picture>

## Notes & limits

- **Storage & execution details:** See [docs/architecture.md](architecture.md) for the `segment-v2.2` / `dict.zst` v7 layout, disk breakdown, and memory architecture.
- **Q3 ranking note:** TalonSearch's Q3 Boolean OR latency includes its default `3×` title-weighted proximity boost via exact title-first Block-Max WAND.
- **Limits:** Synthetic English corpora do not replace domain-specific relevance testing or CJK tokenization (18 Snowball stemmers are built in). Contiguous-range ACL pushdown depends on the clustering prefix `(tenant_id, status, year DESC, id)`; filters off that prefix fall back automatically to cached Roaring bitmaps.

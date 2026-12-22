# TalonSearch Benchmarks

The same documents in 12 engines, from 200,000 to 10 million. TalonSearch is green.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="scorecard-dark.svg">
  <img alt="Four bar charts of index size, server memory, build time and common-word search latency for 12 engines" src="scorecard-light.svg" width="100%">
</picture>

Every kind of search, and where an engine has none:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="queries-dark.svg">
  <img alt="Grid of median times for 10 kinds of search in 12 engines; TalonSearch does all ten in under 0.1 ms" src="queries-light.svg" width="100%">
</picture>

12 engines as the index grows ([all ten kinds of search at 10 million](#all-12-engines-at-1-and-10-million-documents)):

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="growth-dark.svg">
  <img alt="Two line charts of the time of a common search and of server memory for 12 engines from 200,000 to 10 million documents" src="growth-light.svg" width="100%">
</picture>

TalonSearch alone, in more detail:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="scaling-dark.svg">
  <img alt="Four line charts of search time, build time, index size and server memory from 200,000 to 10 million documents" src="scaling-light.svg" width="100%">
</picture>

Every number behind the charts is in the tables below.

## How this was measured

All charts and headline numbers in `README.md` and this document are generated from `bench/results/shootout-200k.json`, `bench/results/compare-10m.json`, `bench/results/scaling-10m.json`, and `bench/results/latest.json` via `bun run bench:charts`. `bun bench/render-charts.ts --check` fails when a chart or table no longer matches its file. The figures in the text of the 12-engine comparison are worked out from the same file by hand.

Sizes are in MiB (1,048,576 bytes) and GiB (1,024 MiB).

All four benchmark sets use the **exact same deterministic Protocol v2 corpus generator** (`bench/corpus.ts`, seed `20261220`, `~666 B/doc`, `127.17 MB` / `121.28 MiB` at 200,000 documents) and the same ten kinds of search (Q1 to Q10).

## 12-Engine Shootout (200,000 docs, isolated Protocol v2)

Measured on the frozen 200,000-document JSONL corpus (`127.17 MB` / `121.28 MiB`, seed `20261220`), 3 alternating isolated rounds per engine on native Linux x86_64 (24 vCPUs, NVMe). All values are 3-round medians.

- **Reproducibility disclosure:** The multi-engine competitor harness (which builds and orchestrates the 11 external search servers and PostgreSQL extensions) lives outside this repository; only its resulting `bench/results/shootout-200k.json` data file is committed here. TalonSearch's own 200K (`bun run bench:full`) and 200K–10M scaling (`bun bench/scaling.ts`) benchmarks run directly from this repository on the exact same corpus generator.
- **How each engine was called:**
  - **In-process:** TalonSearch Embedded (`bun:ffi`), SQLite FTS5 (`bun:sqlite`).
  - **Local HTTP / UDS:** TalonSearch Daemon (HTTP/1.1 Unix socket), Elasticsearch `9.6.0` (HTTP loopback, `-Xms512m -Xmx1g`, single shard, `refresh_interval=-1` during bulk ingest), Apache Solr `9.11.0` (HTTP loopback, `-m 1g`, `queryResultCache` disabled while retaining `filterCache` and `documentCache`), Meilisearch `1.60.2` (HTTP loopback), Typesense `30.2` (HTTP loopback).
  - **Database / Sphinx wire protocol over loopback:** ParadeDB pg_search `0.28.3`, TigerData pg_textsearch `1.6.1` + `pg_trgm`, PostgreSQL 19 Core (`tsvector` + `pg_trgm`), PGroonga `4.1.1` (PostgreSQL wire protocol), Manticore Search RT `32.1.3` and Sphinx Search `3.9.1` (SphinxQL / MySQL protocol).
  - When comparing server engines over a socket, compare against the **TalonSearch (server)** column rather than the in-process one.

### Build, disk, and steady RAM

TalonSearch first, then by build time, fastest first. TalonSearch is measured as a server; in process it uses 52.2 MiB of memory with the same index and build time.

<!-- build:start -->

| Engine                  | Version                   | License       | Query types | Build (s) ↓ | Index on disk (MiB) ↓ | Server memory (MiB) ↓ |
| ----------------------- | ------------------------- | ------------- | :---------: | ----------: | --------------------: | --------------------: |
| **TalonSearch**         | **0.1.0 (segment-v2.2)**  | **MIT**       |  **10/10**  |    **0.24** |             **32.99** |              **33.4** |
| Elasticsearch           | 9.6.0 (-Xms512m -Xmx1g)   | ELv2/AGPL     |    10/10    |        1.50 |                 47.15 |                1488.0 |
| ParadeDB pg_search      | 0.28.3 (PG 19.0)          | AGPL-3.0      |    10/10    |        1.65 |                 44.49 |                 780.0 |
| Meilisearch             | 1.60.2                    | MIT           |    10/10    |        2.35 |                348.64 |                 723.4 |
| Sphinx Search           | 3.9.1 (plain + RT Q10)    | Prop./GPL     |    9/10     |        2.68 |                209.53 |                 318.0 |
| SQLite FTS5             | 3.54.1 (bun:sqlite)       | Public Domain |    9/10     |        2.71 |                118.71 |                 522.5 |
| Apache Solr             | 9.11.0 (-m 1g, uncached)  | Apache-2.0    |    10/10    |        4.35 |                 44.71 |                1567.1 |
| TigerData pg_textsearch | 1.6.1 + pg_trgm (PG 19.0) | PostgreSQL    |    10/10    |        5.26 |                 90.08 |                 592.0 |
| PGroonga                | 4.1.1 / Groonga 16.0.0    | PG/LGPL       |    10/10    |        8.26 |                476.67 |                 618.7 |
| Manticore Search RT     | 32.1.3                    | GPLv3         |    10/10    |        8.46 |                148.97 |                 445.0 |
| PostgreSQL 19 Core      | 19.0 (tsvector + pg_trgm) | PostgreSQL    |    10/10    |        8.76 |                 76.73 |                 979.5 |
| Typesense               | 30.2                      | GPLv3         |    9/10     |       14.46 |                266.32 |                 587.8 |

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
| **Q4** Phrase (`"paid family leave"`)  |                    **0.014** |                    0.021 |        3.54 |          2.67 |                1.95 |        0.99 |               1.75 |    18.17 |              61.61 |         17.28 |        9.06 |                  5.62\* |       N/A |
| **Q5** Infix (`*ueen*`, 488 hits)      |                    **0.003** |                    0.010 |        3.94 |          3.14 |                0.19 |     10.08\* |               1.42 |     0.68 |              0.053 |         0.075 |       0.003 |                   0.053 |      3.10 |
| **Q6** Rare (`subpoena`, 393 hits)     |                    **0.001** |                    0.008 |        0.50 |          1.14 |                0.18 |        0.72 |               0.20 |     0.32 |               0.20 |         0.080 |        0.11 |                   0.031 |      1.86 |
| **Q7** ACL (`handbook` + 3 filters)    |                    **0.003** |                    0.011 |        1.10 |          2.86 |                0.28 |        1.02 |               1.09 |     4.18 |               2.98 |          2.33 |       22.91 |                    1.99 |      9.28 |
| **Q8** Fuzzy (`reimbursment~1`)        |                    **0.004** |                    0.012 |        1.26 |          1.84 |              1.30\* |        1.25 |               0.56 |  16.39\* |             148.48 |           N/A |         N/A |                  147.54 |      5.84 |
| **Q9** Snippet (`"registered nurse"`)  |                    **0.027** |                    0.034 |        4.50 |          3.70 |                1.76 |        2.08 |               0.72 |   117.14 |              42.52 |          9.07 |        8.40 |                  5.37\* |      8.56 |
| **Q10** Live freshness (write + query) |                    **0.006** |                    0.035 |        6.99 |          7.56 |                0.39 |       34.30 |               0.89 |     3.55 |               0.27 |          0.17 |        0.19 |                    0.30 |      1.32 |

<!-- latency:end -->

</details>

At 200,000 documents, TalonSearch in process is fastest on **all 10** queries.

- **Substring search is close.** SQLite FTS5 takes 0.0033 ms to return any 20 matches. TalonSearch takes 0.0029 ms to rank and count all 488 and return the best 20, or 0.010 ms as a server. Asked to rank and count as well, SQLite takes 0.19 ms.
- **Measured later:** TalonSearch's Q1-Q9 times and SQLite's Q5 time come from 5 alternating rounds on 2026-12-21, with the same corpus and timer, after TalonSearch's searches were made faster. Both Q5 times held with the two engines on the same fast core of a processor that mixes fast and slow ones (15 rounds each, ranges of 0.00293 to 0.00299 ms and 0.00328 to 0.00333 ms). The other times are from the original 3 rounds, except the typo row.
- **Typo row, corrected on 2026-12-22:** nine of the other engines had searched for `atendance`, which matches 47,007 documents, and not for `reimbursment`, which matches 24,006. The row now has every engine on `reimbursment`, from the 200,000-document runs of [the comparison below](#all-12-engines-at-1-and-10-million-documents), with that comparison's settings.
- **Four searches added on 2026-12-22:** typo matching in Manticore and PGroonga, phrases in TigerData pg_textsearch, and substrings in Meilisearch. This page used to say these engines had none, or left them empty. TigerData's snippet time is new too: it now finds the phrase first, as the other engines do. All five come from the same comparison and are marked \*.

### What each engine can do

TalonSearch first, then alphabetical.

<!-- engines:start -->

| Engine                  | License       | Query types | Gaps                                                    | Finds a new document in |
| ----------------------- | ------------- | :---------: | ------------------------------------------------------- | ----------------------: |
| **TalonSearch**         | **MIT**       |  **10/10**  | **None**                                                |            **0.035 ms** |
| Apache Solr             | Apache-2.0    |    10/10    | None                                                    |                 6.99 ms |
| Elasticsearch           | ELv2/AGPL     |    10/10    | None                                                    |                 7.56 ms |
| Manticore Search RT     | GPLv3         |    10/10    | Typo matching needs its Buddy helper program            |                 0.39 ms |
| Meilisearch             | MIT           |    10/10    | Substring search is experimental and unranked           |                34.30 ms |
| ParadeDB pg_search      | AGPL-3.0      |    10/10    | Ties can change order between runs                      |                 0.89 ms |
| PGroonga                | PG/LGPL       |    10/10    | Typo matching only when nothing else matches            |                 3.55 ms |
| PostgreSQL 19 Core      | PostgreSQL    |    10/10    | Slow typo matching; ties can change order between runs  |                 0.27 ms |
| Sphinx Search           | Prop./GPL     |    9/10     | No typo matching; live updates need a second index type |                 0.17 ms |
| SQLite FTS5             | Public Domain |    9/10     | No typo matching; filters run after the search          |                 0.19 ms |
| TigerData pg_textsearch | PostgreSQL    |    10/10    | Slow typo matching                                      |                 0.30 ms |
| Typesense               | GPLv3         |    9/10     | No phrases with word forms                              |                 1.32 ms |

<!-- engines:end -->

## Multi-million-document scaling (200K → 10M docs)

Measured directly with `bun bench/scaling.ts` on the exact same Protocol v2 corpus generator (`~666 B/doc`, seed `20261220`, 12 build threads, `256 MiB` bounded-RAM waves, [bench/results/scaling-10m.json](../bench/results/scaling-10m.json)). Each size is built 3 times and searched in 5 fresh processes and 5 fresh servers, and the table has the medians.

Server memory is read with the index files out of the system's cache at the start, so it counts the server's own memory and the parts of the index the searches read. With the files already cached, the system can count over 100 MiB more of them at 10,000,000 documents, and take them back whenever it needs the memory.

The 200,000-document row differs slightly from the 12-engine run above (33.87 MiB and 27.3 MiB of memory, against 32.99 MiB and 33.4 MiB), because that run used an earlier dictionary format and read memory with the files cached. The searches also differ a little: these run on any processor core, fast or slow.

<!-- scaling:start -->

| Documents | Raw JSON (MiB) | Build (s) | Documents per second | Index on disk (MiB) | Server memory (MiB) | Common word (ms) | Boolean OR (ms) | Phrase (ms) | Substring (ms) | Filtered (ms) | Write, then find (ms) |
| --------: | -------------: | --------: | -------------------: | ------------------: | ------------------: | ---------------: | --------------: | ----------: | -------------: | ------------: | --------------------: |
| 200K docs |         121.28 |      0.25 |              793,651 |               33.87 |                27.3 |            0.002 |           0.017 |       0.021 |          0.004 |         0.005 |                 0.010 |
|   1M docs |         606.82 |      1.18 |              848,896 |              169.33 |                33.4 |            0.025 |           0.046 |       0.060 |          0.031 |         0.027 |                 0.007 |
| 2.5M docs |       1,520.08 |      2.94 |              851,209 |              423.78 |                99.4 |            0.031 |           0.047 |       0.069 |          0.079 |         0.057 |                 0.011 |
|   5M docs |       3,042.17 |      5.97 |              837,802 |              848.06 |               151.2 |            0.044 |           0.065 |       0.091 |           0.10 |         0.068 |                 0.012 |
|  10M docs |       6,086.34 |     12.15 |              822,910 |            1,696.62 |               252.7 |            0.069 |           0.085 |        0.11 |           0.15 |         0.083 |                 0.011 |

<!-- scaling:end -->

The searches above ran in process. At 10,000,000 documents, the server answers a common word in 0.077 ms, a Boolean OR in 0.13 ms, a phrase in 0.15 ms, a filtered search in 0.094 ms, and 20 highlighted snippets in 0.13 ms. Fetching one document takes 0.002 ms or less in process at every size, and writing one and finding it 0.007 to 0.012 ms.

## All 12 engines at 1 and 10 million documents

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="queries-10m-dark.svg">
  <img alt="Grid of median times for 10 kinds of search in 12 engines on 10 million documents" src="queries-10m-light.svg" width="100%">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="scorecard-10m-dark.svg">
  <img alt="Four bar charts of index size, server memory, build time and common-word search time for 12 engines on 10 million documents" src="scorecard-10m-light.svg" width="100%">
</picture>

TalonSearch builds first, takes the least disk space, and is the fastest on 9 of the 10 kinds of search, both at 1 million and at 10 million documents.

At 10 million documents, with TalonSearch as a server:

- **Common word:** 0.067 ms. The next engine, TigerData pg_textsearch, takes 21 times as long.
- **The other eight it wins:** the next engine takes from 4.4 times as long (a rare word, Manticore) to 84 times (word forms, Manticore).
- **Part of a word is the one it loses.** SQLite returns any 20 matches in 0.004 ms. TalonSearch takes 0.15 ms to rank and count all 24,942, or 0.13 ms in process.
- **Build:** 12.4 s. Elasticsearch is next and takes 3.0 times as long.
- **Index size:** 1.66 GiB. ParadeDB is next, 20% larger, and keeps the documents in a table that is not counted.
- **Memory:** 589 MiB. Meilisearch needs half of that, 299 MiB. SQLite is third with 1.9 times as much as TalonSearch.
- **Growth:** from 200,000 to 10 million documents, 50 times as many, a common word takes the server 7.6 times as long. In process, without the cost of the connection, it goes from 0.001 to 0.050 ms, 42 times as long. Elasticsearch and Solr hardly slow down (1.04 and 1.45 times) but start at about 1 ms or more. PostgreSQL's own search takes 60 times as long.

The server's memory is higher here than the 252.7 MiB in [the scaling table](#multi-million-document-scaling-200k--10m-docs). Here it is read after nine kinds of search, there after five. The difference comes mostly from the first part-of-a-word or typo search: it unpacks each segment's word lists into memory, over 300 MiB in total, and the server keeps them. The two also count memory differently: proportional size here, resident size there.

**How it was measured**

- **Settings.** Every engine is set up for one server with 32 GB of memory of its own, by its own documentation where that gives a figure. PostgreSQL and its extensions: `shared_buffers` 8 GB, `maintenance_work_mem` 2 GB, 8 index workers. `work_mem` is 32 MB, and 256 MB at 10 million documents, where PGroonga missed matches with 32 MB. At 1 million, PGroonga gave the same count for `nurses` and took 80 and 78 ms for a common word at the two settings. Elasticsearch: 16 GB heap. Solr: 8 GB heap, no result cache, and `minExactCount` 10,000, so that it can stop early as Elasticsearch does. Meilisearch: 21 GiB for indexing. TalonSearch has nothing to set.
- **Steps.** Build the index, stop, take its files out of the system's cache, start again, run nine kinds of search, read memory, then write and find new documents. Each engine runs alone. The figures are medians of 3 runs, or 2 at 10 million documents, where a few times are up to 2.5 times as long in one run as in the other.
- **Memory** is what the engine's processes hold, with shared pages counted once. A Java heap and PostgreSQL's buffers fill to the size they are given, so those figures say more about the settings than about the need.
- **Index size** leaves out the table that PostgreSQL, its extensions and SQLite keep the documents in. With it, ParadeDB takes 7.9 GiB at 10 million documents and SQLite 17.1 GiB. TalonSearch's figure includes the stored text.
- **Same questions, not always the same work.** Each engine gets the same ten kinds of search in its own query language, and returns 20 results. Where an engine counts every match, the counts agree at every size for word forms, part of a word, a rare word and the filtered search. In other searches many engines, TalonSearch among them, stop before they have counted every match.
- **Part of a word:** PostgreSQL, TigerData, ParadeDB, PGroonga, Meilisearch and SQLite return any 20 matches. The others that have it rank the matches first.
- **Settings that are off by default.** Manticore looks for typos with its Buddy helper program, PGroonga with `fuzzy_max_distance_ratio` 0.34, and Meilisearch for parts of words with its experimental `CONTAINS` filter. These, and TigerData's phrases and snippets, were measured after the rest, with one build and 3 fresh starts at each size, and are marked \* in the tables and charts. The build, size and memory figures are without them, and the results file has each setting. With `CONTAINS` on, Meilisearch's index takes 24.7 GiB at 10 million documents, not 16.7.
- **Typos.** PGroonga's setting acts only when nothing else matches. It finds `reimbursment` through word forms, so that column shows its ordinary search. For `handbok`, which only the setting finds, it takes 943 ms at 10 million documents, and Manticore 9.8 ms. PostgreSQL and TigerData look for the typo in titles and codes only. SQLite and Sphinx have no typo search of their own. Typesense finds nothing for a phrase [when word forms are on](https://github.com/typesense/typesense/issues/2672).
- **Not tuned.** The searches run one at a time, on made-up English text, and no engine's experts have checked the settings. The harness is outside this repository; the results are in [bench/results/compare-10m.json](../bench/results/compare-10m.json).

<details>
<summary>Every number at 10,000,000 documents</summary>

<!-- compare-10m:start -->

| Engine                       | Build (s) | Index (MiB) | Memory (MiB) | Common (ms) | Word forms (ms) | Either (ms) | Phrase (ms) | Part of a word (ms) | Rare (ms) | Filtered (ms) | Typo (ms) | Snippets (ms) | New document (ms) |
| ---------------------------- | --------: | ----------: | -----------: | ----------: | --------------: | ----------: | ----------: | ------------------: | --------: | ------------: | --------: | ------------: | ----------------: |
| **TalonSearch (in process)** |      12.5 |       1,697 |          317 |   **0.050** |       **0.063** |    **0.10** |    **0.11** |                0.13 | **0.057** |     **0.080** | **0.091** |      **0.13** |         **0.013** |
| **TalonSearch (server)**     |      12.4 |       1,697 |          589 |       0.067 |           0.075 |        0.12 |        0.14 |                0.15 |     0.065 |          0.11 |      0.12 |          0.15 |             0.027 |
| Apache Solr                  |     168.8 |       3,444 |        8,909 |        1.45 |           43.54 |        5.95 |        3.47 |                1.01 |      0.83 |         11.44 |      5.99 |          3.36 |              9.47 |
| Elasticsearch                |      37.0 |       5,185 |       18,145 |        3.29 |           22.72 |        3.84 |        3.53 |                5.14 |      1.87 |          8.50 |      2.47 |          4.42 |             10.28 |
| Manticore Search RT          |     382.3 |       7,436 |        1,201 |        4.19 |            6.33 |        8.76 |       51.51 |                0.38 |      0.28 |          7.76 |    6.10\* |         25.82 |              0.46 |
| Meilisearch                  |      99.2 |      17,084 |          299 |       11.79 |            8.91 |       14.34 |       11.82 |            243.94\* |      2.08 |          7.45 |     11.57 |         11.43 |            781.43 |
| ParadeDB pg_search           |      45.7 |       2,044 |        3,633 |       13.03 |           15.77 |       15.97 |       35.05 |               25.93 |      0.66 |         18.99 |      8.88 |          9.96 |              0.90 |
| PGroonga                     |     391.9 |      13,057 |        6,581 |      742.33 |          921.78 |       1,062 |      852.07 |               41.59 |     45.13 |        283.26 |  739.36\* |         2,399 |             29.85 |
| PostgreSQL 19 Core           |     378.5 |       3,412 |        8,433 |       1,053 |           1,346 |       2,019 |       3,284 |                4.24 |     18.80 |        290.57 |     3,047 |         2,427 |              0.24 |
| Sphinx Search                |     136.2 |      10,465 |        5,405 |       75.69 |           81.07 |      438.26 |      688.12 |                1.56 |      1.52 |        108.21 |       N/A |        346.08 |              0.25 |
| SQLite FTS5                  |     212.9 |       5,995 |        1,109 |      315.79 |          532.61 |      691.96 |      471.60 |           **0.004** |     16.02 |         1,092 |       N/A |        428.45 |              0.17 |
| TigerData pg_textsearch      |     112.7 |       4,554 |        4,498 |        1.41 |           12.49 |       32.92 |     47.38\* |                4.47 |      0.61 |         17.15 |     2,982 |       31.67\* |              0.79 |
| Typesense                    |     759.7 |      10,175 |        5,705 |      165.61 |          236.93 |      618.78 |         N/A |              112.81 |      5.39 |        308.46 |    166.92 |        306.79 |              0.76 |

<!-- compare-10m:end -->

</details>

<details>
<summary>Every number at 1,000,000 documents</summary>

<!-- compare-1m:start -->

| Engine                       | Build (s) | Index (MiB) | Memory (MiB) | Common (ms) | Word forms (ms) | Either (ms) | Phrase (ms) | Part of a word (ms) | Rare (ms) | Filtered (ms) | Typo (ms) | Snippets (ms) | New document (ms) |
| ---------------------------- | --------: | ----------: | -----------: | ----------: | --------------: | ----------: | ----------: | ------------------: | --------: | ------------: | --------: | ------------: | ----------------: |
| **TalonSearch (in process)** |       1.3 |         169 |           57 |   **0.017** |       **0.019** |   **0.033** |   **0.059** |               0.031 | **0.020** |     **0.026** | **0.027** |     **0.056** |         **0.010** |
| **TalonSearch (server)**     |       1.2 |         169 |           83 |       0.032 |           0.036 |       0.053 |       0.067 |               0.042 |     0.028 |         0.033 |     0.035 |         0.065 |             0.020 |
| Apache Solr                  |      13.5 |         336 |        8,850 |        1.43 |            6.40 |        2.31 |        2.62 |                0.48 |      0.42 |          1.95 |      2.51 |          2.88 |              7.34 |
| Elasticsearch                |       5.5 |         366 |       17,431 |        3.08 |            3.22 |        2.91 |        2.86 |                1.77 |      1.34 |          2.13 |      2.23 |          3.71 |              9.65 |
| Manticore Search RT          |      39.5 |         743 |          172 |        0.72 |            0.96 |        1.23 |        7.05 |                0.20 |      0.19 |          0.75 |    1.66\* |          5.00 |              0.38 |
| Meilisearch                  |       8.8 |       1,786 |          229 |        1.66 |            1.75 |        2.61 |        2.26 |             33.69\* |      0.83 |          1.82 |      2.48 |          2.99 |             99.97 |
| ParadeDB pg_search           |       4.0 |         208 |          700 |        2.31 |            3.09 |        4.70 |        7.25 |                3.41 |      0.25 |          3.51 |      1.57 |          1.50 |              0.89 |
| PGroonga                     |      39.9 |       1,413 |          919 |       77.42 |           94.21 |      108.72 |       86.48 |                2.46 |     12.65 |         20.47 |   73.86\* |        249.14 |              3.65 |
| PostgreSQL 19 Core           |      37.0 |         337 |        1,611 |       93.29 |          148.78 |      219.76 |      316.42 |                0.31 |      1.25 |         20.77 |    753.70 |        218.45 |              0.40 |
| Sphinx Search                |      13.3 |       1,047 |          758 |        6.92 |            9.24 |       53.83 |       81.76 |                0.21 |      0.17 |         10.76 |       N/A |         42.05 |              0.17 |
| SQLite FTS5                  |      16.0 |         593 |          584 |       29.59 |           50.50 |       64.92 |       44.53 |           **0.003** |      0.62 |         46.25 |       N/A |         41.19 |              0.17 |
| TigerData pg_textsearch      |      13.3 |         441 |          635 |        0.28 |            1.41 |        3.39 |      9.41\* |                0.39 |     0.067 |          3.83 |    745.82 |        8.00\* |              0.37 |
| Typesense                    |      72.2 |       1,205 |        1,554 |       20.04 |           29.00 |      146.24 |         N/A |               12.52 |      2.64 |         31.60 |     18.37 |         37.83 |              0.77 |

<!-- compare-1m:end -->

</details>

<details>
<summary>Every number at 200,000 documents, on these settings</summary>

<!-- compare-200k:start -->

| Engine                       | Build (s) | Index (MiB) | Memory (MiB) | Common (ms) | Word forms (ms) | Either (ms) | Phrase (ms) | Part of a word (ms) | Rare (ms) | Filtered (ms) | Typo (ms) | Snippets (ms) | New document (ms) |
| ---------------------------- | --------: | ----------: | -----------: | ----------: | --------------: | ----------: | ----------: | ------------------: | --------: | ------------: | --------: | ------------: | ----------------: |
| **TalonSearch (in process)** |       0.3 |          34 |           60 |   **0.001** |       **0.002** |   **0.012** |   **0.015** |           **0.003** | **0.001** |     **0.004** | **0.004** |     **0.028** |         **0.010** |
| **TalonSearch (server)**     |       0.3 |          34 |           50 |       0.009 |           0.010 |       0.023 |       0.028 |               0.011 |     0.009 |         0.012 |     0.012 |         0.046 |             0.022 |
| Apache Solr                  |       3.6 |          52 |        8,830 |        1.00 |            1.65 |        1.49 |        2.00 |                0.32 |      0.33 |          0.72 |      1.26 |          2.65 |              7.69 |
| Elasticsearch                |       1.7 |          74 |       17,339 |        3.17 |            2.74 |        3.95 |        2.70 |                1.74 |      1.24 |          1.65 |      1.84 |          3.30 |              9.46 |
| Manticore Search RT          |       8.3 |         149 |           84 |        0.28 |            0.30 |        0.41 |        1.82 |                0.18 |      0.18 |          0.28 |    1.30\* |          1.78 |              0.37 |
| Meilisearch                  |       1.9 |         353 |          223 |        0.64 |            0.60 |        0.80 |        0.74 |             10.08\* |      0.60 |          0.95 |      1.25 |          2.02 |             50.94 |
| ParadeDB pg_search           |       1.1 |          45 |          426 |        0.72 |            0.95 |        0.94 |        1.76 |                1.45 |      0.21 |          1.10 |      0.56 |          0.74 |              0.90 |
| PGroonga                     |       8.3 |         477 |          415 |       18.29 |           20.99 |       22.73 |       18.53 |                0.69 |      0.33 |          4.22 |   16.39\* |        118.36 |              3.77 |
| PostgreSQL 19 Core           |       8.0 |          77 |          479 |       17.60 |           35.59 |       51.17 |       62.17 |               0.054 |      0.20 |          4.82 |    148.48 |         43.23 |              0.24 |
| Sphinx Search                |       2.7 |         210 |          323 |        1.54 |            2.01 |       11.11 |       17.50 |               0.078 |     0.077 |          2.29 |       N/A |          9.07 |              0.13 |
| SQLite FTS5                  |       2.8 |         119 |          133 |        5.87 |            9.97 |       12.86 |        8.82 |               0.003 |      0.11 |          7.53 |       N/A |          8.28 |              0.17 |
| TigerData pg_textsearch      |       3.6 |          90 |          288 |        0.18 |            0.29 |        0.78 |      5.62\* |               0.053 |     0.031 |          2.03 |    147.54 |        5.37\* |              0.23 |
| Typesense                    |      14.1 |         267 |          880 |        5.75 |            7.48 |       33.57 |         N/A |                3.57 |      2.32 |         10.17 |      5.84 |          9.07 |              0.77 |

<!-- compare-200k:end -->

</details>

## Self-contained repository benchmark

Run on your own machine in a few seconds (`bench/results/latest.json`, **0.25 s** build, **33.87 MiB** disk on the same 200,000-doc Protocol v2 corpus):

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

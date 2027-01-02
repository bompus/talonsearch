# TalonSearch Benchmarks

The same 1,000,000 documents in 12 engines. TalonSearch is green.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="scorecard-dark.svg">
  <img alt="Four bar charts of index size, server memory, build time and common-word search time for 12 engines on 1 million documents" src="scorecard-light.svg" width="100%">
</picture>

Every kind of search, and where an engine has none:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="queries-dark.svg">
  <img alt="Grid of median times for 10 kinds of search in 12 engines; TalonSearch does all ten in under 0.1 ms on 1 million documents" src="queries-light.svg" width="100%">
</picture>

## At scale: 10 million documents

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="queries-10m-dark.svg">
  <img alt="Grid of median times for 10 kinds of search in 12 engines on 10 million documents" src="queries-10m-light.svg" width="100%">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="scorecard-10m-dark.svg">
  <img alt="Four bar charts of index size, server memory, build time and common-word search time for 12 engines on 10 million documents" src="scorecard-10m-light.svg" width="100%">
</picture>

### As the index grows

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

## Results in words

TalonSearch builds first, takes the least disk space and memory, and is the fastest on 9 of the 10 kinds of search, both at 1 million and at 10 million documents.

At 1 million documents, with TalonSearch as a server:

- **Common word:** 0.011 ms. The next engine, TigerData, takes 25 times as long.
- **The nine kinds it wins:** the next engine takes from 2.6 times as long (a new document, SQLite) to 95 times (a typo, Manticore).
- **Part of a word is the one it loses.** SQLite returns any 20 matches in 0.003 ms. TalonSearch ranks all 2,545 first and takes 0.020 ms, or 0.012 ms in process. SQLite needs 1.16 ms to rank and count them.
- **Build:** 0.87 s. ParadeDB is next and takes 4.6 times as long.
- **Index size:** 175 MiB, with the stored text. ParadeDB is next, 19% larger, and keeps the documents in a table that is not counted.
- **Memory:** 17 MiB as a server, 61 MiB for a process with the library in it. Manticore is next with 230 MiB, 13.4 times as much as the server.

At 10 million documents, as a server:

- **Common word:** 0.024 ms. The next engine, Solr, takes 47 times as long.
- **The nine kinds it wins:** the next engine takes from 1.7 times as long (a new document, SQLite) to 50 times (either of two words, Elasticsearch).
- **Part of a word is the one it loses.** SQLite returns any 20 matches in 0.004 ms. TalonSearch ranks all 24,942 first and takes 0.099 ms, or 0.074 ms in process. [Why SQLite can be that fast](#how-this-was-measured)
- **Build:** 8.4 s. Elasticsearch is next and takes 4.4 times as long.
- **Index size:** 1.72 GiB, with the stored text. ParadeDB is next, 16% larger, and keeps the documents in a table that is not counted.
- **Memory:** 89 MiB as a server, 120 MiB for a process with the library in it. Meilisearch is next with 1,058 MiB, 11.9 times as much as the server.
- **Growth:** from 200,000 to 10 million documents, 50 times as many, a common word takes the server 2.6 times as long (0.009 to 0.024 ms). In process, without the cost of the connection, it goes from 0.001 to 0.014 ms, 15 times as long. Elasticsearch and Solr hardly slow down (1.2 and 1.4 times) but start at 0.8 ms or more. PostgreSQL's own search takes 57 times as long.

## How this was measured

All charts, and the tables on this page, are generated from `bench/results/compare-10m.json` and `bench/results/scaling-10m.json` with `bun run bench:charts`. `bun bench/render-charts.ts --check` fails when one no longer matches its file. The figures in the text come from the same files.

Sizes are in MiB (1,048,576 bytes) and GiB (1,024 MiB). The documents come from [bench/corpus.ts](../bench/corpus.ts), seed `20261220`, about 638 bytes each: 607 MiB of JSON at 1 million, 5.9 GiB at 10 million.

- **Settings.** Every engine is set up for one server with 32 GB of memory of its own, by its own documentation where that gives a figure. PostgreSQL and its extensions: `shared_buffers` 8 GB, `maintenance_work_mem` 2 GB, 8 index workers. `work_mem` 256 MB, because PGroonga missed matches at 10 million documents with 32 MB. Elasticsearch: 16 GB heap. Solr: 8 GB heap and no result cache. Elasticsearch's searches have `track_total_hits` off and Solr's have `minExactCount` 20, so that neither has to count matches beyond the 20 results. Meilisearch: 21 GiB for indexing. TalonSearch builds with 12 threads and has nothing else to set.
- **Steps.** Build the index, stop, take its files out of the system's cache, start again, run nine kinds of search, read memory, then write and find new documents. Each engine runs alone. The figures are medians of 3 runs, or 2 at 10 million documents (3 for PGroonga), measured on 2026-12-22 to 2026-12-29 on the same machine (TalonSearch on 2026-12-29 at 5600 MT/s memory with 0 ms thermal throttling; the other 11 engines on 2026-12-22 and 2026-12-23). At that size a few times are up to 2.2 times as long in one run as in another. Runs during which other work kept the processors busy were set aside and repeated.
- **Loading.** TalonSearch, Sphinx and PostgreSQL with its extensions build from a file. SQLite takes rows in its own process. Elasticsearch, Solr and Manticore get the documents from 8 clients at once, Meilisearch and Typesense in large batches from one. The time ends when every document can be found; merges that Elasticsearch does after that are not counted.
- **Connections.** TalonSearch as a server, PostgreSQL with its extensions, Manticore and Sphinx answer over a Unix socket. Elasticsearch, Solr, Meilisearch and Typesense answer over HTTP on 127.0.0.1; we found no such socket for them. SQLite and TalonSearch in process need no connection.
- **A new document** is written and then found. No engine is asked to wait until the write is on disk, so a power loss can undo the last ones: PostgreSQL runs with `synchronous_commit` off, SQLite with `synchronous` at `NORMAL`, and Elasticsearch with `index.translog.durability` at `async`. Manticore and Sphinx write to disk once a second by default, and TalonSearch when asked to with `persist()`. For Meilisearch and Typesense we found no such setting. Sphinx puts new documents in a second index and searches both.
- **Memory** is what the engine's processes hold, with shared pages counted once. A Java heap and PostgreSQL's buffers fill to the size they are given, so those figures say more about the settings than about the need.
- **Index size** leaves out the table that PostgreSQL, its extensions and SQLite keep the documents in. With it, ParadeDB takes 7.9 GiB at 10 million documents and SQLite 17.1 GiB. TalonSearch's figure includes the stored text.
- **Same questions, not always the same work.** Each engine gets the same ten kinds of search in its own query language, and returns the IDs of 20 results, plus the snippets in the snippet search. The time is for the 20 results; matches are counted in a separate search. Three engines also count in the timed one: Typesense and Sphinx always do, because they look at every match to rank it, and Manticore does unless it finds that it can stop early. We found no setting in their manuals that keeps the best 20 without that. Meilisearch returns an estimate, and for a search by words it counts no further than 1,000 when asked for all. Where an engine counts every match, the counts agree at every size for word forms, part of a word, a rare word and the filtered search. Meilisearch is the exception for word forms: it goes by likeness, so `nurses` finds `nurse` but not `nursing`. In other searches many engines, TalonSearch among them, stop before they have counted every match.
- **Part of a word:** PostgreSQL, TigerData, ParadeDB, PGroonga, Meilisearch and SQLite return any 20 matches, and Elasticsearch and Solr give every match the same score. TalonSearch, Manticore, Sphinx and Typesense rank them. SQLite is so fast because it keeps a second index, of every three letters in a row, reads the first 20 documents that have all of `uee` and `een` next to each other, and stops. So they are the 20 with the lowest IDs, not the best 20, and it finds no part shorter than three letters. It also runs in process, without the round trip that a server needs. SQLite's time for ranking and counting them comes from a separate run at 1 million documents.
- **Settings that are off by default.** Manticore looks for typos with its Buddy helper program, PGroonga with `fuzzy_max_distance_ratio` 0.34, and Meilisearch for parts of words with its experimental `CONTAINS` filter. They were on for the whole run, so the build, size and memory figures include them. `CONTAINS` costs Meilisearch most of all: without it, its index took 16.7 GiB at 10 million documents in an earlier run, not 24.9.
- **Typos.** PGroonga's setting acts only when nothing else matches. It finds `reimbursment` through word forms, so that column shows its ordinary search. For `handbok`, which only the setting finds, it takes 943 ms at 10 million documents, and Manticore 9.8 ms. PostgreSQL and TigerData look for the typo in titles and codes only. SQLite and Sphinx have no typo search of their own. Typesense finds nothing for a phrase [when word forms are on](https://github.com/typesense/typesense/issues/2672), so its snippet search looks for both words and not for the phrase.
- **Not tuned.** The searches run one at a time, on made-up English text, and no engine's experts have checked the settings. The scripts are in [bench/compare](../bench/compare/README.md), and the results in [bench/results/compare-10m.json](../bench/results/compare-10m.json).

### What each engine can do

TalonSearch first, then alphabetical. The last column is at 1 million documents.

<!-- engines:start -->

| Engine                  | Version                   | License       | Query types | Gaps                                                                           | Runs in the browser | Finds a new document in |
| ----------------------- | ------------------------- | ------------- | :---------: | ------------------------------------------------------------------------------ | ------------------- | ----------------------: |
| **TalonSearch**         | **0.1.0**                 | **MIT**       |  **10/10**  | **None**                                                                       | **Yes**             |            **0.019 ms** |
| Apache Solr             | 9.11.0                    | Apache-2.0    |    10/10    | None                                                                           | No                  |                 8.61 ms |
| Elasticsearch           | 9.6.0                     | ELv2/AGPL     |    10/10    | None                                                                           | No                  |                 9.55 ms |
| Manticore Search RT     | 32.1.3                    | GPLv3         |    10/10    | Typo matching needs its Buddy helper program                                   | No                  |                 0.36 ms |
| Meilisearch             | 1.60.2                    | MIT           |    10/10    | Finds only some forms of a word; substring search is experimental and unranked | No                  |               321.72 ms |
| ParadeDB pg_search      | 0.28.3 (PG 19.0)          | AGPL-3.0      |    10/10    | Ties can change order between runs                                             | No                  |                 0.73 ms |
| PGroonga                | 4.1.1 / Groonga 16.0.0    | PG/LGPL       |    10/10    | Typo matching only when nothing else matches                                   | No                  |                 3.40 ms |
| PostgreSQL 19 Core      | 19.0 (tsvector + pg_trgm) | PostgreSQL    |    10/10    | Slow typo matching; ties can change order between runs                         | With PGlite         |                 0.16 ms |
| Sphinx Search           | 3.9.1 (plain + RT Q10)    | Prop./GPL     |    9/10     | No typo matching; live updates need a second index type                        | No                  |                 0.16 ms |
| SQLite FTS5             | 3.54.1 (bun:sqlite)       | Public Domain |    9/10     | No typo matching; filters run after the search                                 | Yes                 |                0.048 ms |
| TigerData pg_textsearch | 1.6.1 + pg_trgm (PG 19.0) | PostgreSQL    |    10/10    | Slow typo matching                                                             | With PGlite         |                 0.12 ms |
| Typesense               | 30.2                      | GPLv3         |    9/10     | No phrases with word forms                                                     | No                  |                 0.57 ms |

<!-- engines:end -->

**Runs in the browser** means the engine itself, in a web page and without a server, going by what each project publishes on 2026-12-28. SQLite FTS5 is timed in a browser in [In the browser, measured](comparison.md#in-the-browser-measured), together with the browser libraries MiniSearch and Orama.

- **SQLite** has [an official WebAssembly build](https://sqlite.org/wasm), with FTS5.
- **PostgreSQL** runs as [PGlite](https://pglite.dev), a build by another project, which also has `pg_trgm` and, as [an extension](https://www.npmjs.com/package/@electric-sql/pglite-pg_textsearch), TigerData's pg_textsearch. ParadeDB and PGroonga are not among [its extensions](https://pglite.dev/extensions/).
- **Groonga**, the engine inside PGroonga, has had [a WebAssembly build](https://github.com/groonga/groonga/tree/main/examples/web) since 2026, but PGroonga has none.
- **Meilisearch** [says that it needs a server](https://github.com/meilisearch/meilisearch-rust/tree/main/examples/web_app). For the others we found no such build.

## Multi-million-document scaling (200K → 10M docs)

Measured with `bun bench/scaling.ts`, which times each search with [Tinybench](https://github.com/tinylibs/tinybench), on the exact same Protocol v2 corpus generator (`~638 B/doc`, seed `20261220`, 12 build threads, `256 MiB` bounded-RAM waves, [bench/results/scaling-10m.json](../bench/results/scaling-10m.json)). Each size is built 3 times and searched in 5 fresh processes and 5 fresh servers, and the table has the medians. It is a separate run from the 12-engine one above, so the times differ a little.

Server memory is read with the index files out of the system's cache at the start, so it counts the server's own memory and the parts of the index the searches read. With the files already cached, the system can count more of them, and take them back whenever it needs the memory.

<!-- scaling:start -->

| Documents | Raw JSON (MiB) | Build (s) | Documents per second | Index on disk (MiB) | Server memory (MiB) | Common word (ms) | Boolean OR (ms) | Phrase (ms) | Substring (ms) | Filtered (ms) | Write, then find (ms) |
| --------: | -------------: | --------: | -------------------: | ------------------: | ------------------: | ---------------: | --------------: | ----------: | -------------: | ------------: | --------------------: |
| 200K docs |         121.28 |      0.19 |            1,047,120 |               35.09 |                12.1 |            0.002 |           0.015 |       0.020 |          0.004 |         0.005 |                 0.007 |
|   1M docs |         606.82 |      0.86 |            1,157,407 |              175.26 |                16.5 |            0.004 |           0.023 |       0.032 |          0.012 |         0.012 |                 0.007 |
| 2.5M docs |       1,520.08 |      2.11 |            1,183,152 |              439.11 |                26.7 |            0.006 |           0.040 |       0.045 |          0.029 |         0.032 |                 0.008 |
|   5M docs |       3,042.17 |      4.26 |            1,174,536 |              878.74 |                40.1 |            0.008 |           0.058 |       0.065 |          0.049 |         0.040 |                 0.014 |
|  10M docs |       6,086.34 |      8.91 |            1,122,712 |            1,758.06 |                65.9 |            0.019 |           0.077 |       0.087 |          0.052 |         0.058 |                 0.017 |

<!-- scaling:end -->

The searches above ran in process; the Filtered column is the mean across all 20 customers (slowest customer 0.067 ms at 10,000,000 documents). Without a customer field at 10,000,000 documents (in process, mean / slowest across filter values): `status` takes 0.089 / 0.11 ms, `status` + `year` 0.038 / 0.082 ms, and `year` alone 0.053 / 0.056 ms. At 10,000,000 documents, the server answers a common word in 0.055 ms, a Boolean OR in 0.077 ms, a phrase in 0.095 ms, a filtered search in 0.079 ms, and 20 highlighted snippets in 0.11 ms. Fetching one document takes 0.003 ms or less in process at every size, and writing one and finding it 0.007 to 0.017 ms.

The server's memory is lower here than in the 12-engine run: 16.5 MiB against 17 at 1 million documents, and 66 against 89 at 10 million. Here it is read after five kinds of search, there after nine. The first search for part of a word or with a typo unpacks each segment's word lists into memory, and the server keeps them.

## Every number

<details>
<summary>Every number at 10,000,000 documents</summary>

<!-- compare-10m:start -->

| Engine                       | Build (s) | Index (MiB) | Memory (MiB) | Common (ms) | Word forms (ms) | Either (ms) | Phrase (ms) | Part of a word (ms) | Rare (ms) | Filtered (ms) | Typo (ms) | Snippets (ms) | New document (ms) |
| ---------------------------- | --------: | ----------: | -----------: | ----------: | --------------: | ----------: | ----------: | ------------------: | --------: | ------------: | --------: | ------------: | ----------------: |
| **TalonSearch (in process)** |       8.4 |       1,758 |          120 |   **0.014** |       **0.025** |       0.077 |   **0.086** |               0.074 | **0.014** |     **0.049** | **0.038** |      **0.11** |         **0.013** |
| **TalonSearch (server)**     |       8.4 |       1,758 |           89 |       0.024 |           0.038 |   **0.072** |       0.088 |               0.099 |     0.024 |         0.074 |     0.070 |          0.11 |             0.030 |
| Apache Solr                  |     165.5 |       3,467 |        8,946 |        1.11 |            0.82 |        5.25 |        1.73 |                0.87 |      0.64 |          0.98 |      5.07 |          2.29 |              9.46 |
| Elasticsearch                |      36.7 |       5,178 |       18,205 |        3.01 |            2.48 |        3.57 |        2.70 |                1.98 |      1.80 |          2.42 |      1.83 |          3.07 |              8.99 |
| Manticore Search RT          |      77.7 |       7,438 |        1,270 |        4.09 |            6.16 |        8.82 |       46.61 |                0.37 |      0.28 |          6.36 |      5.70 |         24.84 |              0.44 |
| Meilisearch                  |     138.7 |      25,624 |        1,058 |       11.39 |            8.47 |       13.79 |       11.28 |              239.80 |      2.00 |          7.27 |     11.28 |         11.10 |             2,188 |
| ParadeDB pg_search           |      46.4 |       2,043 |        3,621 |       14.19 |           16.15 |       16.65 |       35.15 |               25.90 |      0.66 |         19.83 |      9.25 |         10.40 |              0.72 |
| PGroonga                     |     398.2 |      13,057 |        6,577 |      747.25 |          938.00 |       1,079 |      867.71 |               47.42 |     35.61 |        267.15 |    780.11 |         2,410 |             22.93 |
| PostgreSQL 19 Core           |     383.2 |       3,412 |        8,434 |       1,091 |           1,376 |       2,104 |       3,279 |                4.21 |     19.45 |        263.01 |     3,066 |         2,391 |              0.16 |
| Sphinx Search                |     134.1 |      10,465 |        5,483 |       75.70 |           87.95 |      434.59 |      676.20 |                0.97 |      1.13 |        102.33 |       N/A |        343.18 |              0.19 |
| SQLite FTS5                  |     217.9 |       5,995 |        1,107 |      315.15 |          537.79 |      692.54 |      471.50 |           **0.004** |      9.19 |         1,091 |       N/A |        429.78 |             0.050 |
| TigerData pg_textsearch      |     111.7 |       4,554 |        4,527 |        1.44 |           12.76 |       34.09 |       47.17 |                4.37 |      0.60 |         17.13 |     2,984 |         31.86 |              0.62 |
| Typesense                    |     763.4 |      10,209 |        5,698 |      165.40 |          234.37 |      627.51 |         N/A |              112.56 |      4.17 |        306.20 |    164.98 |        309.61 |              1.36 |

<!-- compare-10m:end -->

</details>

<details>
<summary>Every number at 1,000,000 documents</summary>

<!-- compare-1m:start -->

| Engine                       | Build (s) | Index (MiB) | Memory (MiB) | Common (ms) | Word forms (ms) | Either (ms) | Phrase (ms) | Part of a word (ms) | Rare (ms) | Filtered (ms) | Typo (ms) | Snippets (ms) | New document (ms) |
| ---------------------------- | --------: | ----------: | -----------: | ----------: | --------------: | ----------: | ----------: | ------------------: | --------: | ------------: | --------: | ------------: | ----------------: |
| **TalonSearch (in process)** |       0.9 |         175 |           61 |   **0.002** |       **0.004** |   **0.016** |   **0.031** |               0.012 | **0.002** |     **0.007** | **0.007** |     **0.046** |         **0.007** |
| **TalonSearch (server)**     |       0.9 |         175 |           17 |       0.011 |           0.013 |       0.024 |       0.039 |               0.019 |     0.009 |         0.015 |     0.013 |         0.052 |             0.019 |
| Apache Solr                  |      13.5 |         349 |        8,844 |        0.84 |            0.57 |        1.14 |        0.72 |                0.36 |      0.39 |          0.72 |      2.22 |          1.66 |              8.61 |
| Elasticsearch                |       5.6 |         366 |       17,412 |        2.31 |            1.99 |        2.25 |        1.67 |                1.39 |      0.92 |          1.44 |      1.56 |          2.48 |              9.55 |
| Manticore Search RT          |       8.3 |         743 |          230 |        0.60 |            0.86 |        1.21 |        7.05 |                0.18 |      0.17 |          0.97 |      1.27 |          4.73 |              0.36 |
| Meilisearch                  |      14.8 |       2,699 |          402 |        1.59 |            1.35 |        2.07 |        1.79 |               33.70 |      0.37 |          1.42 |      2.50 |          2.55 |            321.72 |
| ParadeDB pg_search           |       4.0 |         208 |          698 |        2.30 |            3.13 |        5.07 |        7.18 |                3.38 |      0.23 |          3.52 |      1.55 |          1.50 |              0.73 |
| PGroonga                     |      40.3 |       1,413 |          919 |       78.40 |           95.48 |      113.49 |       88.50 |                2.84 |     10.19 |         22.59 |     80.96 |        252.50 |              3.40 |
| PostgreSQL 19 Core           |      38.3 |         337 |        1,611 |       94.11 |          147.22 |      222.00 |      316.71 |                0.30 |      1.27 |         22.25 |    755.42 |        222.48 |              0.16 |
| Sphinx Search                |      13.7 |       1,047 |          747 |        7.21 |            9.33 |       54.64 |       82.49 |                0.14 |      0.16 |         13.25 |       N/A |         42.81 |              0.16 |
| SQLite FTS5                  |      16.0 |         593 |          583 |       29.66 |           51.12 |       66.00 |       45.45 |           **0.003** |      0.62 |         46.16 |       N/A |         40.65 |             0.048 |
| TigerData pg_textsearch      |      13.3 |         441 |        1,325 |        0.28 |            1.44 |        3.43 |        9.75 |                0.39 |     0.068 |          4.00 |    757.35 |          8.09 |              0.12 |
| Typesense                    |      73.6 |       1,206 |        1,678 |       19.07 |           27.66 |      143.34 |         N/A |               11.56 |      0.92 |         30.46 |     18.87 |         37.50 |              0.57 |

<!-- compare-1m:end -->

</details>

<details>
<summary>Every number at 200,000 documents, on these settings</summary>

<!-- compare-200k:start -->

| Engine                       | Build (s) | Index (MiB) | Memory (MiB) | Common (ms) | Word forms (ms) | Either (ms) | Phrase (ms) | Part of a word (ms) | Rare (ms) | Filtered (ms) | Typo (ms) | Snippets (ms) | New document (ms) |
| ---------------------------- | --------: | ----------: | -----------: | ----------: | --------------: | ----------: | ----------: | ------------------: | --------: | ------------: | --------: | ------------: | ----------------: |
| **TalonSearch (in process)** |       0.2 |          35 |           69 |   **0.001** |       **0.002** |   **0.011** |   **0.015** |           **0.003** | **0.001** |     **0.003** | **0.002** |     **0.034** |         **0.007** |
| **TalonSearch (server)**     |       0.2 |          35 |           11 |       0.009 |           0.010 |       0.019 |       0.022 |               0.010 |     0.009 |         0.011 |     0.009 |         0.041 |             0.019 |
| Apache Solr                  |       3.5 |          52 |        8,840 |        0.80 |            0.54 |        0.63 |        0.59 |                0.29 |      0.27 |          0.61 |      1.12 |          1.49 |              8.19 |
| Elasticsearch                |       1.7 |          74 |       17,357 |        2.54 |            1.97 |        2.32 |        1.83 |                1.76 |      1.12 |          1.46 |      1.52 |          2.54 |              9.43 |
| Manticore Search RT          |       1.6 |         149 |          142 |        0.25 |            0.29 |        0.47 |        1.97 |                0.17 |      0.17 |          0.28 |      1.09 |          2.04 |              0.35 |
| Meilisearch                  |       2.7 |         541 |          269 |        0.57 |            0.61 |        0.73 |        1.13 |               10.87 |      0.37 |          0.93 |      1.06 |          1.80 |            129.95 |
| ParadeDB pg_search           |       1.2 |          45 |          427 |        0.70 |            0.89 |        0.93 |        1.74 |                1.42 |      0.19 |          1.08 |      0.54 |          0.70 |              0.76 |
| PGroonga                     |       8.3 |         477 |          414 |       20.06 |           21.51 |       23.16 |       18.62 |                0.68 |      0.33 |          4.14 |     17.43 |        117.35 |              3.33 |
| PostgreSQL 19 Core           |       8.2 |          77 |          479 |       19.09 |           36.12 |       51.78 |       63.06 |               0.052 |      0.19 |          4.82 |    148.39 |         43.38 |              0.17 |
| Sphinx Search                |       2.6 |         210 |          325 |        1.52 |            1.99 |       10.93 |       17.38 |               0.066 |     0.070 |          2.29 |       N/A |          9.03 |              0.15 |
| SQLite FTS5                  |       2.7 |         119 |          135 |        5.87 |           10.06 |       13.12 |        8.99 |               0.003 |      0.11 |          8.83 |       N/A |          8.29 |             0.050 |
| TigerData pg_textsearch      |       3.5 |          90 |          422 |        0.18 |            0.29 |        0.82 |        5.45 |               0.051 |     0.029 |          2.03 |    149.79 |          5.43 |             0.089 |
| Typesense                    |      14.7 |         267 |          892 |        4.65 |            6.17 |       32.86 |         N/A |                2.39 |      0.45 |          9.18 |      4.44 |          8.80 |              0.63 |

<!-- compare-200k:end -->

</details>

## Self-contained repository benchmark

Run on your own machine in a few seconds (`bench/results/latest.json`, **0.20 s** build, **34.44 MiB** disk on the same 200,000-doc Protocol v2 corpus):

```sh
cargo build --release -p talonsearch-ffi -p talonsearchd
bun run bench:full    # 200k Protocol v2 corpus (121.28 MiB / 127.17 MB JSONL)
bun run bench:charts  # regenerate all dual-theme SVGs
```

In this run, a common word takes 0.001 ms in process, a Boolean OR 0.011 ms, a phrase 0.015 ms and 20 highlighted snippets 0.038 ms. A common word over a Unix socket takes 0.010 ms.

## Since v0.1.0: before and after

Measured on 2027-01-02, with both versions on the same quiet machine: `bun bench/release-metrics.ts` runs them in turns, 10 times each, with 200,000 documents (Protocol v2). A value is the middle one of the runs, and a change compares each run with the one of the other version beside it. Every run is in [release-metrics.json](../bench/results/release-metrics.json). The comparison with other search engines above is a separate run.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="version-delta-dark.svg">
  <img alt="Bars of the change from v0.1.0 to v0.2.0 in time, memory, sizes, build time and processor instructions" src="version-delta-light.svg" width="100%">
</picture>

What a user waits for:

| Time                               | v0.1.0 ↓ (ms) | v0.2.0 ↓ (ms) | Change |
| ---------------------------------- | ------------: | ------------: | -----: |
| Index 200,000 documents            |           200 |           200 |  -0.3% |
| Open                               |         0.125 |         0.138 | +10.5% |
| One word                           |        0.0012 |        0.0012 |   0.0% |
| Rare word                          |        0.0010 |        0.0010 |  +2.3% |
| Two words                          |        0.0051 |        0.0052 |  +1.3% |
| Either of two words                |         0.011 |         0.011 |  -0.4% |
| Phrase                             |         0.015 |         0.014 |  -1.6% |
| Part of a word                     |        0.0031 |        0.0031 |  +1.2% |
| Typo                               |        0.0021 |        0.0022 |  +7.3% |
| As you type                        |         0.012 |         0.012 |  -2.7% |
| Newest first                       |         0.027 |         0.028 |  +1.1% |
| Page 50                            |         0.031 |         0.030 |  -1.8% |
| With documents                     |         0.021 |         0.021 |  -1.6% |
| With highlights                    |         0.031 |         0.031 |  -0.6% |
| Facets                             |         0.032 |         0.032 |  -0.7% |
| All matching IDs                   |          1.32 |          1.06 | -19.7% |
| 20 customers                       |         0.055 |         0.055 |  -0.8% |
| 3 statuses                         |        0.0070 |        0.0070 |  -0.5% |
| 5 years                            |         0.016 |         0.013 | -16.1% |
| One document by ID                 |        0.0026 |        0.0026 |  +0.1% |
| Write one, find it                 |        0.0078 |        0.0075 |  -4.1% |
| Replace 10,000                     |          22.6 |          21.9 |  -3.8% |
| Delete 10,000                      |          1.91 |          0.83 | -56.3% |
| Merge all                          |           142 |           134 |  -6.6% |
| Replace 100,000 in tens, merge all |           383 |           380 |  -0.2% |

Opening an index takes about 0.01 ms longer, and a search with a typo about 0.0002 ms longer.

| Most memory in use                    | v0.1.0 ↓ (MiB) | v0.2.0 ↓ (MiB) | Change |
| ------------------------------------- | -------------: | -------------: | -----: |
| Most while indexing 200,000 documents |            271 |            277 |  +2.5% |
| Most, all operations                  |            414 |            433 |  +4.4% |
| Most while searching                  |             74 |             75 |  +1.2% |

What you download or store. The programs grew with what this version added. The browser engine can now leave out languages:

| Size                                             | v0.1.0 ↓ (KiB) | v0.2.0 ↓ (KiB) | Change |
| ------------------------------------------------ | -------------: | -------------: | -----: |
| Library                                          |          9,420 |         10,701 | +13.6% |
| Library, compressed                              |          3,490 |          3,988 | +14.3% |
| Command talonsearch                              |         12,529 |         15,027 | +19.9% |
| Command talonsearch, compressed                  |          4,974 |          5,945 | +19.5% |
| Server talonsearchd                              |          9,524 |         11,100 | +16.5% |
| Server talonsearchd, compressed                  |          3,665 |          4,273 | +16.6% |
| Browser engine, English, compressed              |            982 |            508 | -48.3% |
| Browser engine for a bundle, English, compressed |            982 |            560 | -42.9% |
| Browser engine, all languages, compressed        |            982 |            625 | -36.3% |
| Index of 200,000 documents                       |         35,933 |         35,271 |  -1.8% |

Building TalonSearch from its source, 3 times each. With a prebuilt package you never wait for this:

| Build                                    | v0.1.0 ↓ (s) | v0.2.0 ↓ (s) | Change |
| ---------------------------------------- | -----------: | -----------: | -----: |
| Release build                            |          102 |          127 | +23.3% |
| Release build after a change to the core |           96 |          121 | +26.7% |

Processor instructions (`bun bench/count.ts`, 100,000 documents, one core). Fewer instructions do not always mean less time:

| Work                  |         v0.1.0 |        v0.2.0 |  Change |
| --------------------- | -------------: | ------------: | ------: |
| One word              |        138,172 |       133,699 |  -3.24% |
| One rare word         |         57,592 |        58,332 |  +1.28% |
| Two words             |        366,630 |       373,206 |  +1.79% |
| Either of two words   |        528,815 |       534,824 |  +1.14% |
| Phrase                |        727,742 |       722,053 |  -0.78% |
| Part of a word        |        200,469 |       202,382 |  +0.95% |
| Typo                  |        250,324 |       251,582 |  +0.50% |
| Newest first          |        621,629 |       652,482 |  +4.96% |
| With documents        |        485,984 |       482,956 |  -0.62% |
| With highlights       |        940,397 |       953,858 |  +1.43% |
| Customer filter       |        129,891 |       130,414 |  +0.40% |
| Customer filter, most |        140,689 |       141,366 |  +0.48% |
| Status                |         67,671 |        68,033 |  +0.53% |
| Status, most          |         71,671 |        72,034 |  +0.51% |
| Status and year       |         64,181 |        64,529 |  +0.54% |
| Status and year, most |         73,786 |        74,135 |  +0.47% |
| Year                  |         85,091 |        72,012 | -15.37% |
| Year, most            |         97,058 |        84,004 | -13.45% |
| Write                 |    709,160,322 |   709,403,886 |  +0.03% |
| Merge                 | 11,518,223,654 | 9,635,568,881 | -16.35% |

What v0.1.0 could not do, with 50,000 documents (CJK: 20,000 documents of CJK text, from the small index in [bench/run.ts](../bench/run.ts)):

| Feature                            | v0.2.0 ↓ (ms) |
| ---------------------------------- | ------------: |
| Grouped results (`group_by`)       |          0.86 |
| Filter: `any` branches             |         0.028 |
| Filter: nested `all`               |        0.0032 |
| Filter by document ID              |         0.093 |
| Matching IDs with scores           |          0.72 |
| CJK sub-term (`検索`)              |        0.0011 |
| CJK inside a compound (`京タワー`) |         0.134 |

The pre-built `.tsb` browser bundle is timed in [the browser comparison](comparison.md#in-the-browser-measured). `talonsearch index-site` has no row here: the harness has no Markdown-site corpus, and `pulldown-cmark` is not a dependency of this repository, so no like-for-like run exists yet.

## Notes & limits

- **Storage & execution details:** See [docs/architecture.md](architecture.md) for the `segment-v2.3` / `dict.zst` layout, disk breakdown, and memory architecture.
- **Q3 ranking note:** TalonSearch's Q3 Boolean OR latency includes its default `3×` title-weighted proximity boost via exact title-first Block-Max WAND.
- **Limits:** Synthetic English corpora do not replace domain-specific relevance testing. CJK text is matched as overlapping character bigrams, not split into words (28 Snowball stemmers are built in for other languages). Contiguous-range ACL pushdown depends on [the order on disk](fields.md#the-words): the customer, the first `filter`, and the first `number` or `date`. Other filters read the values of their field.

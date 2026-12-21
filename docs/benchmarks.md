# TalonSearch Benchmarks

All charts and headline numbers in `README.md` are generated directly from `bench/results/shootout-200k.json`, `bench/results/scaling-10m.json`, and `bench/results/latest.json` via `bun run bench:charts` and verified before release by `bun bench/check-benchmarked.mjs`.

## 12-Engine Shootout (200,000 docs, isolated Protocol v2)

Measured on the same frozen 200,000-document JSONL corpus (`127.17 MB`, seed `20261220`), 3 alternating isolated rounds per engine on native Linux x86_64 (24 vCPUs, NVMe). All values are 3-round medians. Elasticsearch `9.6.0` (`-Xms512m -Xmx1g`, single shard, `refresh_interval=-1` during bulk ingest) and Apache Solr `9.11.0` (`-m 1g`, `queryResultCache` disabled for uncached Lucene execution while retaining `filterCache` & `documentCache`) verified exact totals (`Q2=41,807`, `Q5=488`, `Q6=393`, `Q7=776`).

### Build, disk, and steady RAM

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

| Query                                  | Talon (Emb.) | Talon (Daemon) | Elasticsearch |  Solr | `pg_search` | `pg_textsearch` | Manticore RT | Meilisearch | Sphinx | SQLite FTS5 | PG 19 Core | Typesense | PGroonga |
| -------------------------------------- | -----------: | -------------: | ------------: | ----: | ----------: | --------------: | -----------: | ----------: | -----: | ----------: | ---------: | --------: | -------: |
| **Q1** Common (`overtime`)             |   **0.0022** |         0.0084 |         2.535 | 2.034 |       0.707 |           0.184 |        0.273 |       0.639 |  1.539 |       5.924 |     15.460 |     5.386 |   16.917 |
| **Q2** Stem (`nurses`, 41,807 hits)    |   **0.0039** |         0.0091 |         2.301 | 2.368 |       0.906 |           0.284 |        0.307 |       0.722 |  1.998 |      10.228 |     35.285 |     7.176 |   20.391 |
| **Q3** Boolean OR (`family \| leave`)  |   **0.0161** |         0.0185 |         4.450 | 7.585 |       0.970 |           0.783 |        0.427 |       1.134 | 10.966 |      13.134 |     50.514 |    32.950 |   22.484 |
| **Q4** Phrase (`"paid family leave"`)  |   **0.0199** |         0.0221 |         2.671 | 3.544 |       1.748 |             N/A |        1.953 |       0.993 | 17.283 |       9.056 |     61.606 |       N/A |   18.166 |
| **Q5** Infix (`*ueen*`, 488 hits)      |       0.0079 |         0.0121 |         3.139 | 3.944 |       1.415 |           0.053 |        0.187 |         N/A |  0.075 |   **0.003** |      0.053 |     3.096 |    0.684 |
| **Q6** Rare (`subpoena`, 393 hits)     |   **0.0017** |         0.0079 |         1.135 | 0.504 |       0.203 |           0.031 |        0.184 |       0.725 |  0.080 |       0.111 |      0.199 |     1.856 |    0.323 |
| **Q7** ACL (`handbook` + 3 filters)    |   **0.0053** |         0.0109 |         2.859 | 1.097 |       1.088 |           1.985 |        0.281 |       1.025 |  2.333 |      22.906 |      2.975 |     9.276 |    4.176 |
| **Q8** Fuzzy (`reimbursment~1`)        |   **0.0053** |         0.0109 |         1.714 | 0.815 |       0.677 |         146.377 |          N/A |       0.655 |    N/A |         N/A |    149.158 |     7.104 |      N/A |
| **Q9** Snippet (`"registered nurse"`)  |   **0.0387** |         0.0447 |         3.704 | 4.501 |       0.717 |           1.045 |        1.756 |       2.080 |  9.066 |       8.397 |     42.519 |     8.564 |  117.138 |
| **Q10** Live freshness (write + query) |   **0.0056** |         0.0347 |         7.560 | 6.991 |       0.885 |           0.297 |        0.385 |      34.304 |  0.170 |       0.187 |      0.265 |     1.319 |    3.549 |

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="compare-disk-dark.svg">
  <img alt="Bar chart comparing index size on disk across TalonSearch and 11 competing engines" src="compare-disk-light.svg" width="760">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="compare-build-dark.svg">
  <img alt="Bar chart comparing full build time across TalonSearch and 11 competing engines" src="compare-build-light.svg" width="760">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="compare-latency-dark.svg">
  <img alt="Comparison matrix of median query latency across 6 workloads" src="compare-latency-light.svg" width="760">
</picture>

---

## Multi-million-document scaling (200K → 10M docs)

Measured on deterministic Zipfian corpora (`~650 B/doc`, 12 build threads, `256 MiB` bounded-RAM waves, [bench/results/scaling-10m.json](../bench/results/scaling-10m.json)).

|    Docs |   Raw JSONL |   Segs | Build (s) | Throughput |  Index Disk | Bytes/Doc |   Daemon RSS |   Q1 Common |   Q4 Phrase |  Q3 Bool OR |      Q7 ACL |    Q5 Infix |   `getDoc` |   Q10 Live |
| ------: | ----------: | -----: | --------: | ---------: | ----------: | --------: | -----------: | ----------: | ----------: | ----------: | ----------: | ----------: | ---------: | ---------: |
|    200K |    130.3 MB |      1 |      0.43 |     463k/s |     37.9 MB |     199 B |      35.0 MB |      9.9 µs |      3.6 µs |      2.9 µs |      8.8 µs |      2.3 µs |     5.1 µs |     5.8 µs |
|      1M |    652.6 MB |      3 |      1.94 |     516k/s |    189.3 MB |     199 B |      87.5 MB |     26.5 µs |      9.5 µs |      3.9 µs |     36.0 µs |      8.7 µs |     5.3 µs |     5.7 µs |
|    2.5M |     1.60 GB |      7 |      4.68 |     534k/s |    507.6 MB |     213 B |     195.2 MB |     29.5 µs |     24.5 µs |      4.0 µs |     38.2 µs |     20.7 µs |     5.9 µs |     5.5 µs |
|      5M |     3.19 GB |     13 |      9.23 |     542k/s |  1,038.1 MB |     218 B |     322.9 MB |     40.3 µs |     28.5 µs |     23.5 µs |     43.2 µs |     25.0 µs |     7.3 µs |     6.1 µs |
| **10M** | **6.39 GB** | **26** | **18.21** | **549k/s** | **2.05 GB** | **220 B** | **559.8 MB** | **53.3 µs** | **36.5 µs** | **25.7 µs** | **72.3 µs** | **24.5 µs** | **5.8 µs** | **7.5 µs** |

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="scaling-dark.svg">
  <img alt="Scaling matrix for TalonSearch from 200,000 to 10,000,000 documents" src="scaling-light.svg" width="760">
</picture>

- **Notes at 10M docs:** Single-pass cross-segment dictionary lookup, exact `(kth_score, max_ext_id)` tie-safe O(1) segment skipping, and Rayon parallel fan-out keep all queries well under a millisecond even across 26 segments (`Q1_common` 99.5%-corpus term: `53.3 µs` embedded / `80.2 µs` daemon; `Q2_stem`: `24.7 µs`; `Q6_rare`: `7.5 µs`; `Q8_fuzzy`: `75.5 µs`; `Q9_snippet` 20 highlighted snippets: `599.9 µs` embedded / `623.6 µs` daemon), while random `getDoc` (`5.8 µs`) and live write-to-search freshness (`7.5 µs`) stay flat across 50× growth.

---

## Self-contained repository benchmark

Run on your own machine in a few seconds:

```sh
cargo build --release -p talonsearch-ffi -p talonsearchd
bun run bench:full    # 200k synthetic Zipfian docs (233 MB JSONL)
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

## Methodology & storage profile

- **Default storage profile (`segment-v2.2`):** 16-byte `TermMeta` (`-50%` `TermDict` heap RAM), compact title-only posting/position index (`title_postings.bin` / `title_positions.bin`), flat byte-arena parallel build (`ArenaStrMap`), Rayon parallel multi-segment query fan-out with lock-free `AtomicU32` threshold propagation, pooled `Bun.connect` HTTP/1.1 UDS client + zero-serde daemon search response writer, index-time DocID clustering (`(tenant_id, status, year DESC, id)`), sampled skip tables (`SKIP_STRIDE = 32`) with per-stride `max_qtf` + title/code bitmasks, exact title-first Block-Max WAND with inline proximity and `min_q6` pruning, segment-scoped byte-capped FIFO filter cache, tiered multi-segment LSM with `O(N_L0)` flushes (`12.6 ms` for 1,000 docs on 200k), wave-bounded parallel compaction, flat `O(1)` `docids.bin` + lazy `O(log N)` sorted permutation reverse map, copy-on-write delta tombstones, varint-delta `BlockHeader`, adaptive PFOR-BP128 postings & flipped mixed TFs with fused SIMD prefix-sum decoding, zero-Zstd PFOR-BP128 unshifted body positions, inline pulsed `df == 1` singletons, columnar Zstd level-9 dictionary-trained 8-doc docstore blocks (configurable `4 | 8 | 16` via `IndexSchema.docstore_block_size`), Zstd-compressed `roaring.bin`, streaming Zstd `dict.zst` + lazy delta-varint `infix.zst` + block-level 3-gram body-infix index, fixed worker pool + Unix `poll(2)` idle keep-alive multiplexer, and `mimalloc` arena purging.
- **Disk breakdown on the 200k shootout corpus (`32.99 MB` total):** `positions.bin` `11.64 MB` (zero Zstd), `postings.bin` `11.45 MB`, `docstore.bin` `5.85 MB` (`+ 126 KB` idx/dict, 8-doc Zstd level-9 blocks), `title_postings.bin` `1.70 MB` + `title_positions.bin` `0.86 MB`, `docids.bin` `0.76 MB` (flat 4 B/doc O(1)), `dict.zst` `0.42 MB`, `roaring.bin` `0.12 MB`, `infix.zst` `0.05 MB`.
- **Daemon RSS breakdown (`talonsearchd`):** `33.4 MB` steady after all Q1–Q10 (matching Protocol v2's post-query `memEnd.rssMB`). Embedded FFI RSS (`52.2 MB`) includes the Bun host process baseline.
- **Q3 ranking note:** TalonSearch's `Q3` Boolean OR latency (`0.0160 ms` embedded / `0.0186 ms` daemon) includes its default `3×` title-weighted proximity boost via exact title-first Block-Max WAND over `title_postings.bin` / `title_positions.bin` with inline register-only proximity scoring and strict `threshold > non_title_max` early termination.
- **Limits:** Synthetic English corpora do not substitute for domain-specific relevance testing or CJK tokenization (18 Snowball European/Arabic/Tamil/Turkish stemmers are built in). Contiguous-range ACL pushdown depends on the clustering prefix `(tenant_id, status, year DESC, id)`; filters off that prefix fall back cleanly to cached Roaring bitmaps.

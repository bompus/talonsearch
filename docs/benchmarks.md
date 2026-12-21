# TalonSearch Benchmarks

All charts and headline numbers in `README.md` are generated directly from `bench/results/shootout-200k.json` and `bench/results/latest.json` via `bun run bench:charts` and verified before release by `bun bench/check-benchmarked.mjs`.

## 10-Engine Shootout (200,000 docs, isolated Protocol v2)

Measured on the same frozen 200,000-document JSONL corpus (`127.17 MB`, seed `20261220`), 3 alternating isolated rounds per engine on native Linux x86_64 (24 vCPUs, NVMe). All values are 3-round medians.

### Build, disk, and steady RAM

| Engine                           | License       |   Caps    | Build (s) | Index disk (MB) | Steady RSS (MB) |
| -------------------------------- | ------------- | :-------: | --------: | --------------: | --------------: |
| **TalonSearch 0.1.0 (Daemon)**   | **MIT**       | **10/10** | **0.275** |       **29.78** |        **38.2** |
| **TalonSearch 0.1.0 (Embedded)** | **MIT**       | **10/10** | **0.275** |       **29.78** |            54.7 |
| ParadeDB `pg_search 0.28.3`      | AGPL-3.0      |   10/10   |     1.648 |           44.49 |           780.0 |
| Meilisearch `1.60.2`             | MIT           |   9/10    |     2.349 |          348.64 |           723.4 |
| Sphinx `3.9.1`                   | Prop./GPL     |   9/10    |     2.678 |          209.53 |           318.0 |
| SQLite `3.54.1` FTS5             | Public Domain |   9/10    |     2.710 |          118.71 |           522.5 |
| TigerData `pg_textsearch 1.6.1`  | PostgreSQL    |   9/10    |     5.257 |           90.08 |           592.0 |
| PGroonga `4.1.1`                 | PG/LGPL       |   9/10    |     8.260 |          476.67 |           618.7 |
| Manticore Search `32.1.3` RT     | GPLv3         |   9/10    |     8.460 |          148.97 |           445.0 |
| PostgreSQL `19.0` core           | PostgreSQL    |   10/10   |     8.764 |           76.73 |           979.5 |
| Typesense `30.2`                 | GPLv3         |   9/10    |    14.464 |          266.32 |           587.8 |

### All 10 query archetypes (p50 ms)

| Query                                             | Talon (Emb.) | Talon (Daemon) | `pg_search` | `pg_textsearch` | Manticore RT | Meilisearch | Sphinx | SQLite FTS5 | PG 19 Core | Typesense | PGroonga |
| ------------------------------------------------- | -----------: | -------------: | ----------: | --------------: | -----------: | ----------: | -----: | ----------: | ---------: | --------: | -------: |
| **Q1** Common (`overtime`)                        |   **0.0013** |         0.0169 |       0.707 |           0.184 |        0.273 |       0.639 |  1.539 |       5.924 |     15.460 |     5.386 |   16.917 |
| **Q2** Stem (`nurses`, 41,807 hits)               |   **0.0023** |         0.0179 |       0.906 |           0.284 |        0.307 |       0.722 |  1.998 |      10.228 |     35.285 |     7.176 |   20.391 |
| **Q3** Boolean OR (`family \| leave`)             |   **0.0191** |         0.0400 |       0.970 |           0.783 |        0.427 |       1.134 | 10.966 |      13.134 |     50.514 |    32.950 |   22.484 |
| **Q4** Phrase (`"paid family leave"`)             |   **0.0219** |         0.0426 |       1.748 |             N/A |        1.953 |       0.993 | 17.283 |       9.056 |     61.606 |       N/A |   18.166 |
| **Q5** Infix (`*ueen*`, 488 hits)                 |       0.0052 |         0.0206 |       1.415 |           0.053 |        0.187 |         N/A |  0.075 |   **0.003** |      0.053 |     3.096 |    0.684 |
| **Q6** Rare (`subpoena`, 393 hits)                |   **0.0012** |         0.0168 |       0.203 |           0.031 |        0.184 |       0.725 |  0.080 |       0.111 |      0.199 |     1.856 |    0.323 |
| **Q7** ACL (`handbook` + 3 filters)               |   **0.0035** |         0.0195 |       1.088 |           1.985 |        0.281 |       1.025 |  2.333 |      22.906 |      2.975 |     9.276 |    4.176 |
| **Q8** Fuzzy (`reimbursment~1`; `atend~1` 6.3 µs) |   **0.0040** |         0.0205 |       0.677 |         146.377 |          N/A |       0.655 |    N/A |         N/A |    149.158 |     7.104 |      N/A |
| **Q9** Snippet (`"registered nurse"`)             |   **0.0298** |         0.0557 |       0.717 |           1.045 |        1.756 |       2.080 |  9.066 |       8.397 |     42.519 |     8.564 |  117.138 |
| **Q10** Live freshness (write + query)            |   **0.0044** |         0.0580 |       0.885 |           0.297 |        0.385 |      34.304 |  0.170 |       0.187 |      0.265 |     1.319 |    3.549 |

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="compare-disk-dark.svg">
  <img alt="Bar chart comparing index size on disk across TalonSearch and 9 competing engines" src="compare-disk-light.svg" width="760">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="compare-build-dark.svg">
  <img alt="Bar chart comparing full build time across TalonSearch and 9 competing engines" src="compare-build-light.svg" width="760">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="compare-latency-dark.svg">
  <img alt="Comparison matrix of median query latency across 6 workloads" src="compare-latency-light.svg" width="760">
</picture>

---

## Multi-million-document scaling (200K → 10M docs)

Measured on deterministic Zipfian corpora (`~650 B/doc`, 12 build threads, `256 MiB` bounded-RAM waves, [bench/results/scaling-10m.json](../bench/results/scaling-10m.json)).

|    Docs |   Raw JSONL |   Segs | Build (s) | Throughput |  Index Disk | Bytes/Doc |   Daemon RSS |    Q4 Phrase |   Q3 Bool OR |       Q7 ACL |    Q5 Infix |    `getDoc` |   Q10 Live |
| ------: | ----------: | -----: | --------: | ---------: | ----------: | --------: | -----------: | -----------: | -----------: | -----------: | ----------: | ----------: | ---------: |
|    200K |    130.3 MB |      1 |      0.72 |     279k/s |     35.6 MB |     187 B |      31.8 MB |       4.4 µs |      17.2 µs |       8.3 µs |      2.3 µs |      7.4 µs |     5.7 µs |
|      1M |    652.6 MB |      3 |      3.97 |     252k/s |    178.0 MB |     187 B |     111.5 MB |      11.2 µs |      52.8 µs |      33.6 µs |      8.2 µs |      8.1 µs |     6.0 µs |
|      2M |     1.28 GB |      6 |      7.09 |     282k/s |    375.1 MB |     197 B |     181.2 MB |      28.6 µs |     118.6 µs |      68.2 µs |     16.1 µs |      8.5 µs |     5.5 µs |
|      5M |     3.20 GB |     13 |     15.11 |     331k/s |    966.5 MB |     203 B |     342.5 MB |      45.8 µs |     254.6 µs |     184.0 µs |     39.9 µs |      8.1 µs |     5.8 µs |
| **10M** | **6.39 GB** | **26** | **31.24** | **320k/s** | **1.91 GB** | **205 B** | **491.2 MB** | **163.3 µs** | **312.4 µs** | **377.5 µs** | **74.3 µs** | **39.6 µs** | **7.5 µs** |

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="scaling-dark.svg">
  <img alt="Scaling matrix for TalonSearch from 200,000 to 10,000,000 documents" src="scaling-light.svg" width="760">
</picture>

- **Notes at 10M docs:** High-df queries scanning all 26 segments stay low-millisecond (`Q1_common` 99.5%-corpus term: `1.17 ms` embedded / `1.62 ms` daemon; `Q8_fuzzy`: `1.34 ms`; `Q9_snippet` 20 highlighted snippets over 2M phrase matches: `5.04 ms` embedded / `5.37 ms` daemon), while random `getDoc` (`39.6 µs`) and live write-to-search freshness (`7.5 µs`) remain nearly flat across 50× growth.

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

- **Default storage profile (`segment-v2.1`):** Index-time DocID clustering (`(tenant_id, status, year DESC, id)`), sampled skip tables (`SKIP_STRIDE = 32`) with per-stride `max_qtf` + title/code bitmasks and O(1) next-checkpoint guard, exact title-first Block-Max WAND with inline proximity and `min_q6` pruning, segment-scoped byte-capped FIFO filter cache, tiered multi-segment LSM with `O(N_L0)` flushes (`13.2 ms` for 1,000 docs on 200k), wave-bounded parallel compaction with size-ratio tail preservation, flat `O(1)` `docids.bin` + lazy `O(log N)` sorted permutation reverse map (`1.2 µs` random `getDoc`, `3.2 µs` existing-doc overwrite on clustered 200k), copy-on-write delta tombstones (`3.95 µs/op` across 2,000 sequential overwrites), varint-delta `BlockHeader`, adaptive PFOR-BP128 postings & flipped mixed TFs with fused SIMD prefix-sum decoding, zero-Zstd PFOR-BP128 unshifted body positions, inline pulsed `df == 1` singletons, columnar Zstd level-9 dictionary-trained 16-doc docstore blocks with small-flush hard-linked dict inheritance, Zstd-compressed `roaring.bin`, streaming Zstd `dict.zst` + lazy delta-varint `infix.zst` + block-level 3-gram body-infix index, cross-segment top-K threshold propagation, global cross-segment BM25F IDF, fixed worker pool + Unix `poll(2)` idle keep-alive multiplexer (`10,000` concurrent keep-alive sockets, zero per-request `setsockopt` syscalls), and `mimalloc` arena purging.
- **Disk breakdown on the 200k shootout corpus (`29.78 MB` total):** `positions.bin` `11.64 MB` (zero Zstd), `postings.bin` `11.45 MB` (includes sampled skip tables + stride metadata), `docstore.bin` `5.24 MB` (`+ 79 KB` idx/dict), `docids.bin` `0.76 MB` (flat 4 B/doc O(1)), `dict.zst` `0.43 MB`, `roaring.bin` `0.12 MB`, `infix.zst` `0.05 MB`.
- **Node.js native Node-API (`talonsearch/native` on Node v26.15.1, 200k corpus):** `Q1_common` **`2.31 µs`** (`132×` faster than Node HTTP `fetch` `305.85 µs`), `Q2_stem` `4.54 µs`, `Q3_or` `49.52 µs`, `Q4_phrase` `26.94 µs`, `Q7_acl` `4.27 µs`, `Q9_snippet` `35.76 µs` (measured before the Iteration 1–7 query optimizations).
- **Daemon RSS breakdown (`talonsearchd`):** `38.2 MB` steady after all Q1–Q10 (matching Protocol v2's post-query `memEnd.rssMB`; `26.4 MB` while holding 1,024 idle keep-alive sockets open). Embedded FFI RSS (`54.7 MB`) includes the Bun host process baseline.
- **Q3 ranking note:** TalonSearch's `Q3` Boolean OR latency (`0.0191 ms` embedded / `0.0400 ms` daemon) includes its default `3×` title-weighted proximity boost via exact title-first Block-Max WAND with inline register-only proximity scoring and strict `threshold > non_title_max` early termination (higher relevance than pure bag-of-words BM25).
- **Limits:** Synthetic English corpora do not substitute for domain-specific relevance testing or CJK/multilingual tokenization (which is not yet built into `v0.1.0`). Contiguous-range ACL pushdown depends on the clustering prefix `(tenant_id, status, year DESC, id)`; filters off that prefix fall back cleanly to cached Roaring bitmaps.

# TalonSearch Benchmarks

All charts and headline numbers in `README.md` are generated directly from `bench/results/shootout-200k.json` and `bench/results/latest.json` via `bun run bench:charts` and verified before release by `bun bench/check-benchmarked.mjs`.

## 10-Engine Shootout (200,000 docs, isolated Protocol v2)

Measured on the same frozen 200,000-document JSONL corpus (`127.17 MB`, seed `20261220`), 3 alternating isolated rounds per engine on native Linux x86_64 (24 vCPUs, NVMe). All values are 3-round medians.

### Build, disk, and steady RAM

| Engine                           | License       |   Caps    | Build (s) | Index disk (MB) | Steady RSS (MB) |
| -------------------------------- | ------------- | :-------: | --------: | --------------: | --------------: |
| **TalonSearch 0.1.0 (Daemon)**   | **MIT**       | **10/10** | **0.748** |       **40.05** |       **148.6** |
| **TalonSearch 0.1.0 (Embedded)** | **MIT**       | **10/10** | **0.750** |       **40.05** |           238.2 |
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

| Query                                      | Talon (Emb.) | Talon (Daemon) | `pg_search` | `pg_textsearch` | Manticore RT | Meilisearch | Sphinx | SQLite FTS5 | PG 19 Core | Typesense | PGroonga |
| ------------------------------------------ | -----------: | -------------: | ----------: | --------------: | -----------: | ----------: | -----: | ----------: | ---------: | --------: | -------: |
| **Q1** Common (`overtime`)                 |   **0.0027** |         0.0094 |       0.707 |           0.184 |        0.273 |       0.639 |  1.539 |       5.924 |     15.460 |     5.386 |   16.917 |
| **Q2** Stem (`nurses`, 41,807 hits)        |   **0.0060** |         0.0171 |       0.906 |           0.284 |        0.307 |       0.722 |  1.998 |      10.228 |     35.285 |     7.176 |   20.391 |
| **Q3** Boolean OR (`family \| leave`)      |   **0.0201** |         0.0277 |       0.970 |           0.783 |        0.427 |       1.134 | 10.966 |      13.134 |     50.514 |    32.950 |   22.484 |
| **Q4** Phrase (`"paid family leave"`)      |   **0.3782** |         0.4898 |       1.748 |             N/A |        1.953 |       0.993 | 17.283 |       9.056 |     61.606 |       N/A |   18.166 |
| **Q5** Infix (`*ueen*`, 488 hits)          |       0.0093 |         0.0160 |       1.415 |           0.053 |        0.187 |         N/A |  0.075 |   **0.003** |      0.053 |     3.096 |    0.684 |
| **Q6** Rare (`subpoena`, 393 hits)         |   **0.0020** |         0.0086 |       0.203 |           0.031 |        0.184 |       0.725 |  0.080 |       0.111 |      0.199 |     1.856 |    0.323 |
| **Q7** ACL (`handbook` + 3 filters)        |   **0.0553** |         0.0629 |       1.088 |           1.985 |        0.281 |       1.025 |  2.333 |      22.906 |      2.975 |     9.276 |    4.176 |
| **Q8** Fuzzy (`atendance` -> `attendance`) |   **0.0046** |         0.0116 |       0.677 |         146.377 |          N/A |       0.655 |    N/A |         N/A |    149.158 |     7.104 |      N/A |
| **Q9** Snippet (`"registered nurse"`)      |   **0.3819** |         0.3849 |       0.717 |           1.045 |        1.756 |       2.080 |  9.066 |       8.397 |     42.519 |     8.564 |  117.138 |
| **Q10** Live freshness (write + query)     |   **0.0113** |         0.0181 |       0.885 |           0.297 |        0.385 |      34.304 |  0.170 |       0.187 |      0.265 |     1.319 |    3.549 |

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

## Self-contained repository benchmark

Run on your own machine in a few seconds:

```sh
cargo build --release -p talonsearch-ffi -p talonsearchd
bun run bench:full    # 200k synthetic Zipfian docs (233 MB JSONL)
bun run bench:charts  # regenerate all dual-theme SVGs
```

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="speed-dark.svg">
  <img alt="Bar chart comparing TalonSearch transport p50 latency across native FFI, hybrid live reader, IPC Unix socket, and HTTP Unix socket" src="speed-light.svg" width="760">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="queries-dark.svg">
  <img alt="Bar chart of TalonSearch native FFI p50 latency across all nine query archetypes" src="queries-light.svg" width="760">
</picture>

## Methodology & storage profile

- **Default storage profile (`zstd_dict3_cold9`):** SIMD-BP128 postings, inline pulsed `df == 1` singletons, 8-bit LUT BM25+, zstd level-3 dictionary-trained 128-doc position blocks, zstd level-9 dictionary-trained 16-doc docstore blocks, 32-key front-coded term/surface dictionaries with delta-varint gram postings, and delta-bitpacked `docids.bin`.
- **Disk breakdown on the 200k shootout corpus (`40.05 MB` total):** `postings.bin` `18.08 MB`, `positions.bin` `13.86 MB` (`+ 31 KB` dict), `docstore.bin` `6.73 MB` (`+ 174 KB` idx/dict), `roaring.bin` `0.89 MB`, `dict.zst` `0.25 MB`, `docids.bin` `0.03 MB`.
- **Limits:** Synthetic English corpora do not substitute for domain-specific relevance testing or CJK/multilingual tokenization (which is not yet built into `v0.1.0`).

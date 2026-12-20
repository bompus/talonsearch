# TalonSearch Guide

## Transports & Deployment Patterns

TalonSearch exposes one consistent typed API across three transports:

1. **Universal HTTP / Unix Domain Socket (`TalonHttpClient`, zero native deps):**
   Connects to `talonsearchd` via standard `fetch` (`http://127.0.0.1:7700` or `{ baseUrl: "http://localhost", unix: "/run/talonsearch.sock" }` on Bun). Works from Node.js, Bun, Deno, browsers, Edge workers, Python, PHP, Go, and `curl`.
2. **Ultra-low-latency native FFI (`TalonNativeIndex` via `bun:ffi`):**
   Loads `libtalonsearch_ffi` in-process for ~2–6 µs searches with zero network or HTTP framing overhead.
3. **Hybrid single-writer / multi-reader live sync (`openReadOnlyLive` + `state.shm`):**
   Run one writer (`talonsearchd` or a dedicated `talonsearch-pg-cdc` worker) owning writes, `l0.wal`, and compactions. Co-located application workers open the same directory with `TalonNativeIndex.openReadOnlyLive(...)` — sharing the OS page cache with zero duplicate RAM and checking `state.shm` in ~1 ns per query to auto-tail new WAL writes or swap compacted segments atomically.
4. **Persistent line-framed IPC (`TalonIpcClient`):**
   Connects to `talonsearchd --ipc-unix` or `--ipc-addr` over a persistent socket when multiple processes share one daemon without HTTP header overhead.

## Per-Index Schema (`IndexSchema`)

Each index persists its configuration in `schema.json`:

```json
{
  "stemmer": "english",
  "min_infix_len": 2,
  "weight_title": 3.0,
  "weight_code": 2.5,
  "weight_body": 1.0,
  "synonyms": [["writeup", "warning", "disciplinary"]]
}
```

- Set `"stemmer": "none"` on admin, user, SKU, or identifier indexes to prevent plural/morphological merging on exact substring lookups.
- Set `"min_infix_len": null` on pure full-text indexes that do not need `*substring*` queries to save dictionary space.

## Query Syntax

- Keyword / OR (with title-weighted proximity boost): `family | leave` or `family OR leave`
- Boolean AND: `overtime AND california`
- Exact phrase: `"paid family leave"`
- Substring infix (2/3-gram dictionary index): `@(title,code) *ueen*`
- Bounded Damerau-Levenshtein fuzzy typo search: `reimbursment~1`

## Bun / Elysia Integration

```ts
import { TalonNativeIndex } from "talonsearch";
import { registerTalonRoutes } from "talonsearch/elysia";

const reader = TalonNativeIndex.openReadOnlyLive(libPath, "./data/articles");
registerTalonRoutes(app, reader, "/api/search");
```

## PostgreSQL `pgoutput` Logical-Replication CDC

`crates/talonsearch-pg-cdc` decodes PostgreSQL `pgoutput` v1 binary WAL frames (`Begin`, `Relation`, `Insert`, `Update`, `Delete`, `Commit`, `Truncate`), maps table columns via `TableMapping` into `TalonEngine::upsert_live` / `delete_live`, and atomically persists `lsn.checkpoint` on every `Commit`.

1. Enable `wal_level = logical` in PostgreSQL.
2. Create a publication: `CREATE PUBLICATION talon_pub FOR TABLE public.articles;`
3. Map table columns with `TableMapping` and feed incoming `XLogData` payloads into `CdcProcessor::apply_raw_message`.

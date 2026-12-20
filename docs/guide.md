# TalonSearch Guide

## Transports & Deployment Patterns

TalonSearch exposes one consistent typed API across two transports and three deployment modes:

1. **Universal HTTP / Unix Domain Socket (`TalonHttpClient`, zero native deps):**
   Connects to `talonsearchd` via standard `fetch` (`http://127.0.0.1:7700` or `{ baseUrl: "http://localhost", unix: "/run/talonsearch.sock" }` on Bun). Works from Node.js >=22.12, Bun, Deno, browsers, Edge workers, Python, PHP, Go, and `curl`.
2. **Embedded native FFI (`TalonNativeIndex` via `talonsearch/native`):**
   Auto-resolves precompiled `@talonsearch/<os>-<arch>` binaries (or `TALONSEARCH_LIB_PATH` / local `target/release/`) and executes standard queries over the zero-JSON binary fast path (`talon_search_fast`).
3. **Hybrid single-writer / multi-reader live sync (`openReadOnlyLive` + `state.shm`):**
   Run one writer (`talonsearchd` or `talonsearch-pg-cdc`) owning writes, `l0.wal`, and compactions. Co-located application workers open the same directory with `TalonNativeIndex.openReadOnlyLive("./data/articles")` — sharing the OS page cache with zero duplicate RAM and checking `state.shm` in ~1 ns per query to auto-tail new WAL writes or swap compacted segments atomically.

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

## Bun / Elysia Example

```ts
import { Elysia } from "elysia";
import { TalonNativeIndex } from "talonsearch/native";

const reader = TalonNativeIndex.openReadOnlyLive("./data/articles");
const app = new Elysia().get("/api/search", ({ query }) =>
  reader.search(query.q ?? "", { limit: Number(query.limit ?? 20) }),
);
```

## PostgreSQL `pgoutput` Logical-Replication CDC

`talonsearch-pg-cdc` speaks the PostgreSQL v3 logical-replication wire protocol (`replication=database`, `pgoutput` v1 binary protocol, `SCRAM-SHA-256` auth, and `rustls` TLS) with zero external drivers:

1. Enable `wal_level = logical` in PostgreSQL.
2. Create a publication: `CREATE PUBLICATION talon_pub FOR TABLE public.articles;`
3. Write a JSON `TableMapping` mapping table columns to TalonSearch fields.
4. Run with `--create-slot --backfill` on first launch to stream a snapshot-consistent `COPY ... TO STDOUT` backfill before seamlessly switching to live WAL streaming and crash-safe `lsn.checkpoint` resume:

```bash
PGPASSWORD=... ./target/release/talonsearch-pg-cdc \
  --host 127.0.0.1 --port 5432 --user cdc_user --database app \
  --sslmode prefer --slot talon_slot --publication talon_pub \
  --create-slot --backfill \
  --index-dir ./data/articles --mapping ./mapping.json
```

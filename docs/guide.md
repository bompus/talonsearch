# TalonSearch Guide

## Transports & Deployment Patterns

TalonSearch exposes one consistent typed API across three entrypoints:

1. **Universal HTTP / Unix Domain Socket (`talonsearch`, zero native deps):**
   Connects to `talonsearchd` via standard `fetch` (`http://127.0.0.1:7700` or `{ baseUrl: "http://localhost", unix: "/run/talonsearch.sock" }` on Bun). Works on Node.js >=22.12, Bun, Deno, Cloudflare Workers, and browsers.
2. **Framework HTTP Handlers (`talonsearch/handler`, zero deps):**
   - `createTalonHandler(backend, opts?)` → standard Web Fetch `(req: Request) => Promise<Response>` for Hono, Elysia, `Bun.serve`, Deno, Workers, Next.js App Router, SvelteKit, Remix / React Router, Astro, and Nitro.
   - `createTalonNodeHandler(backend, opts?)` → Node `(req, res)` wrapper for Express, Fastify, Koa, and `node:http`.
   - Both accept either a `TalonNativeIndex` or `{ client: TalonHttpClient, index: "articles" }` and support an `authorize(req, ctx)` hook that injects/overrides server-side ACL filters (e.g. `tenant_id`).
3. **Embedded & Hybrid Live Reader (`talonsearch/native`, Bun + Node.js):**
   Auto-resolves precompiled `@talonsearch/<os>-<arch>` binaries (or `TALONSEARCH_LIB_PATH` / local `target/release/`) via `bun:ffi` on Bun and zero-dependency Node-API (`process.dlopen`) on Node.js. Standard queries (`limit <= 256`, `offset === 0`, no facets/snippets/`include_docs`) run over the zero-JSON binary fast path (`talon_search_fast`). Use `TalonNativeIndex.openReadOnlyLive("./data/articles")` alongside a single writer (`talonsearchd` or `talonsearch-pg-cdc`, enforced by `writer.lock`) for atomic `state.shm` live sync with zero socket overhead.

## Framework Handler Examples

### Hono / Elysia / Bun.serve / Next.js App Router (Web Fetch)

```ts
import { createTalonHandler } from "talonsearch/handler";
import { TalonHttpClient } from "talonsearch";

const client = new TalonHttpClient({ baseUrl: "http://127.0.0.1:7700" });

export const searchHandler = createTalonHandler(
  { client, index: "articles" },
  {
    maxLimit: 50,
    authorize(req) {
      const tenantId = Number(req.headers.get("x-tenant-id"));
      if (!tenantId) {
        return new Response(JSON.stringify({ ok: false, error: "unauthorized" }), { status: 401 });
      }
      return { tenant_id: tenantId, status: "active" };
    },
  },
);
// Hono:    app.all("/api/search", (c) => searchHandler(c.req.raw));
// Elysia:  app.all("/api/search", ({ request }) => searchHandler(request));
// Next.js: export const GET = searchHandler; export const POST = searchHandler;
```

### Express / Fastify / `node:http`

```ts
import http from "node:http";
import { TalonHttpClient } from "talonsearch";
import { createTalonNodeHandler } from "talonsearch/handler";

const client = new TalonHttpClient({ baseUrl: "http://127.0.0.1:7700" });
const handler = createTalonNodeHandler(
  { client, index: "articles" },
  { authorize: () => ({ tenant_id: 7 }) },
);

http.createServer((req, res) => void handler(req, res)).listen(3000);
```

## HTTP API (`talonsearchd`)

```bash
talonsearchd \
  --data-dir ./data \
  --http 127.0.0.1:7700 \
  --http-unix /tmp/talonsearch.sock \
  --cors-origin https://app.example.com
```

| Method & Route                             | Purpose                                                                                                                                                           |
| ------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `GET /`                                    | Service name, version, and index count                                                                                                                            |
| `GET /health`                              | Version and loaded index list                                                                                                                                     |
| `GET /indexes`                             | Sorted list of index names                                                                                                                                        |
| `POST /indexes/:name`                      | Create empty index or build from `jsonl_path` (`409` if exists)                                                                                                   |
| `DELETE /indexes/:name`                    | Unload and remove an index directory                                                                                                                              |
| `GET /indexes/:name/stats`                 | Schema, L1 `SegmentMeta`, `segment_count`, and live `l0_docs` count                                                                                               |
| `GET /indexes/:name/search?q=...&limit=20` | Query-string search (`offset`, `tenant_id`, `status`, `category`, `year_min`, `year_max`, `exact_total`, `facets`, `proximity`, `highlight_body`, `include_docs`) |
| `POST /indexes/:name/search`               | JSON search (`{ "q": "..." }` or structured `{ "query": { "kind": "..." } }`, supports `limit`, `offset`, `include_docs`, `highlight_body`)                       |
| `POST /indexes/:name/msearch`              | Batch up to 128 searches in one round-trip (`{ "requests": [...] }` or bare JSON array; parallelized via Rayon when `>= 4`)                                       |
| `POST /indexes/:name/documents`            | Upsert single JSON object, JSON array, or NDJSON batch (`?mode=segment` builds and commits an immutable segment directly)                                         |
| `POST /indexes/:name/documents/get`        | Batch fetch stored documents (`{ "ids": [1, 2] }` or bare array)                                                                                                  |
| `DELETE /indexes/:name/documents`          | Batch delete documents by ID (`{ "ids": [1, 2] }` or bare array)                                                                                                  |
| `GET /indexes/:name/documents/:id`         | Fetch a single stored document by unsigned 64-bit `id` (`404` if missing or deleted)                                                                              |
| `DELETE /indexes/:name/documents/:id`      | Delete document by unsigned 64-bit `id`                                                                                                                           |
| `POST /indexes/:name/flush`                | Flush L0 memtable into a new immutable sorted segment in `O(N_L0)` time (optional `{ "threads": N }`)                                                             |
| `POST /indexes/:name/compact`              | Collapse all segments + L0 WAL into one optimal compacted segment (optional `{ "threads": N }`)                                                                   |

## Document, Schema & Structured Query JSON

### `DocInput`

```json
{
  "id": 1001,
  "tenant_id": 7,
  "category": "law",
  "status": "active",
  "year": 2026,
  "code": "LAW-1001",
  "title": "Paid Family Leave",
  "body": "Full document body stored for highlighted snippets."
}
```

### `IndexSchema` (`schema.json`)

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

- Use `"stemmer": "none"` on admin/SKU/username indexes for exact surface matching.
- Use `"min_infix_len": null` to omit 2/3-gram infix tables when `*substring*` search is unused.

### Query Syntax & Structured `QueryKind`

String syntax (`q`):

- Keyword / OR (with title-weighted proximity boost): `family | leave` or `family OR leave`
- Boolean AND: `overtime AND california`
- Exact phrase: `"paid family leave"`
- Substring infix: `@(title,code) *ueen*`
- Fuzzy edit distance (1–2): `atendance~1` or `~atendance`

Structured JSON (`query.kind` is lowercase `"terms" | "phrase" | "infix" | "fuzzy"`):

```json
{
  "query": { "kind": "phrase", "terms": ["registered", "nurse"], "highlight_body": true },
  "filter": { "tenant_id": 7, "status": "active", "year_min": 2023 },
  "limit": 20
}
```

## PostgreSQL `pgoutput` Logical-Replication CDC

`talonsearch-pg-cdc` speaks PostgreSQL v3 logical replication (`pgoutput` v1, `SCRAM-SHA-256`, `rustls` TLS) with zero database driver dependencies, per-transaction batching, and `UnchangedToast` preservation.

Example `mapping.json`:

```json
{
  "schema": "public",
  "table": "articles",
  "id_col": "id",
  "title_col": "title",
  "code_col": "slug",
  "body_col": "body",
  "tenant_id_col": "tenant_id",
  "category_col": "category",
  "status_col": "status",
  "year_col": "year"
}
```

Run with `--create-slot --backfill` on first launch (`DATABASE_URL`, `PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE`, `PGSSLMODE`, and `PGSSLROOTCERT` env vars supported):

```bash
./target/release/talonsearch-pg-cdc \
  --url "$DATABASE_URL" \
  --sslmode require --sslrootcert /etc/ssl/certs/rds-ca.pem \
  --slot talon_slot --publication talon_pub \
  --create-slot --backfill --compact-every 1000 \
  --index-dir ./data/articles --mapping ./mapping.json
```

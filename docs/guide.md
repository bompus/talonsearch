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

- **No built-in authentication:** `talonsearchd` binds `127.0.0.1` by default and exposes index/document write routes without authentication. Bind only to loopback (`127.0.0.1`) or a local Unix socket (`--http-unix`), or place it behind an authenticated reverse proxy (`SECURITY.md`).
- Start with `--read-only-live` (`TALONSEARCH_READ_ONLY_LIVE=1`) when serving an index directory written by `talonsearch-pg-cdc` (avoids `writer.lock` conflict and syncs live via `state.shm`).
- HTTP limits: `64 MiB` max request body, `64 KiB` max total headers, `60 s` total header/read deadline, `30 s` write timeout, up to `10,000` concurrent idle keep-alive connections on Unix (`1,024` on Windows); `Transfer-Encoding: chunked` returns `501` (send `Content-Length`). Error responses return `{"ok":false,"code":"<machine_code>","error":"<message>"}`.

| Method & Route                             | Purpose                                                                                                                                                                                                                                                                                                                        |
| ------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `GET /`                                    | Service name, version, and supported route list                                                                                                                                                                                                                                                                                |
| `GET /health`                              | Version and loaded index list                                                                                                                                                                                                                                                                                                  |
| `GET /indexes`                             | Sorted list of index names                                                                                                                                                                                                                                                                                                     |
| `POST /indexes/:name`                      | Create empty index or build from `jsonl_path` (`409` if exists)                                                                                                                                                                                                                                                                |
| `DELETE /indexes/:name`                    | Unload and remove an index directory                                                                                                                                                                                                                                                                                           |
| `GET /indexes/:name/stats`                 | Schema, L1 `SegmentMeta`, `segment_count`, and live `l0_docs` count                                                                                                                                                                                                                                                            |
| `GET /indexes/:name/search?q=...&limit=20` | Query-string search (`offset`, `tenant_id`, `status`, `category`, `year_min`, `year_max`, `sort_by`, `exact_total`, `facets`, `proximity`, `highlight_body`, `highlight_pre`, `highlight_post`, `snippet_chars`, `include_docs`, `explain`, `w_title`, `w_code`, `w_body`)                                                     |
| `POST /indexes/:name/search`               | JSON search (`{ "q": "..." }` or structured `{ "query": { "kind": "..." } }`, supports `filter`, `exclude_terms`, `field_weights`, `sort_by`, `limit`, `offset`, `need_exact_total`, `need_facets`, `enable_proximity_boost`, `include_docs`, `highlight_body`, `highlight_pre`, `highlight_post`, `snippet_chars`, `explain`) |
| `POST /indexes/:name/msearch`              | Batch up to 128 searches in one round-trip (`{ "requests": [...] }` or bare JSON array; parallelized via Rayon when `>= 4`)                                                                                                                                                                                                    |
| `POST /indexes/:name/documents`            | Upsert single JSON object, JSON array, or NDJSON batch (`?mode=segment` builds and commits an immutable segment directly)                                                                                                                                                                                                      |
| `POST /indexes/:name/documents/get`        | Batch fetch stored documents (`{ "ids": [1, 2] }` or bare array)                                                                                                                                                                                                                                                               |
| `DELETE /indexes/:name/documents`          | Batch delete documents by ID (`{ "ids": [1, 2] }` or bare array)                                                                                                                                                                                                                                                               |
| `GET /indexes/:name/documents/:id`         | Fetch a single stored document by unsigned 64-bit `id` (`404` if missing or deleted)                                                                                                                                                                                                                                           |
| `DELETE /indexes/:name/documents/:id`      | Delete document by unsigned 64-bit `id`                                                                                                                                                                                                                                                                                        |
| `POST /indexes/:name/flush`                | Flush L0 memtable into a new immutable sorted segment in `O(N_L0)` time (optional `{ "threads": N }`)                                                                                                                                                                                                                          |
| `POST /indexes/:name/compact`              | Compact all segments + L0 WAL into wave-bounded segments (one segment up to `400,000` docs, multiple `400,000`-doc waves above that; optional `{ "threads": N }`)                                                                                                                                                              |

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
  "docstore_block_size": 8,
  "synonyms": [["writeup", "warning", "disciplinary"]]
}
```

- Use `"stemmer": "none"` on admin/SKU/username indexes for exact surface matching, or choose from 18 Snowball languages (`arabic`, `danish`, `dutch`, `english`, `finnish`, `french`, `german`, `greek`, `hungarian`, `italian`, `norwegian`, `portuguese`, `romanian`, `russian`, `spanish`, `swedish`, `tamil`, `turkish`).
- Use `"min_infix_len": null` to omit 2/3-gram infix tables when `*substring*` search is unused.
- Use `"docstore_block_size": 4 | 8 | 16` (default `8`) to tune snippet/`getDoc` decode latency vs docstore disk footprint.

### Query Syntax & Structured `QueryKind`

String syntax (`q`):

- Keyword / OR (with title-weighted proximity boost): `family | leave` or `family OR leave`
- Boolean AND & exclusion: `overtime AND california`, `family -overtime`, `policy NOT draft`
- Field scope prefix: `@title ...`, `@code ...`, `@body ...`, `@(title,code) ...`
- Exact & slop phrase: `"paid family leave"`, `"family leave"~3`
- Prefix wildcard: `pol*` or `@title pol*` (supports `highlight_body: true`)
- Substring infix (`len >= 2`): `*ueen*`, `@(title,code) *ueen*`, multi-term infix OR (`*overtime*|*wage*` / `*a* OR *b*`), and multi-term infix AND (`*health* *care*` / `*a* AND *b*`) with optional `-exclude`
- Fuzzy edit distance (1–2): `atendance~1` or `~atendance`
- Match-all (filter / facet / sort only): `""` or `*`
- Query-time options: `field_weights: { title, code, body }` (uses unnormalized weighted TF saturation over decoded positions rather than index-time length-normalized packed TFs, so it runs slower than default packed scoring), `sort_by: "relevance" | "year_desc" | "year_asc" | "id_asc" | "id_desc"`, richer `filter` (`tenant_ids`, `statuses`, `exclude_statuses`, `categories`, `exclude_categories`), `highlight_pre`/`highlight_post`/`snippet_chars`, and `explain: true`.
- Limits and semantics: `total_hits` defaults to early-terminated counts unless `need_exact_total: true`; prefix expansion caps at `4,096` surfaces per segment; fuzzy edit distance caps at `2` (UTF-8 byte distance, max 63 bytes) and phrase slop caps at `32`; empty inclusion arrays (`tenant_ids: []`, `statuses: []`, `categories: []`) fail closed with `0` hits; `tenant_id: 0`, `year: 0`, and `status: ""` / `category: ""` match literally in filters and sorts while being omitted from facet buckets; nested parentheses and compound mixed clauses (e.g. `"phrase" AND term`) are not supported; non-alphanumeric punctuation is stripped into token separators.
- Snippets (`highlight_body: true`): highlights matched terms (centering on the densest multi-term cluster and wrapping all matched terms), phrases, and prefix queries (`worktree*`) with `<mark>...</mark>` by default (customizable via `highlight_pre`, `highlight_post`, `snippet_chars`; falls back to `title`/`code` when `body` has no match). Escape or sanitize snippets before rendering as raw HTML in web UIs.

Structured JSON (`query.kind` is lowercase `"terms" | "phrase" | "prefix" | "infix" | "infix_terms" | "fuzzy" | "match_all"`):

```json
{
  "query": { "kind": "phrase", "terms": ["registered", "nurse"], "highlight_body": true },
  "filter": { "tenant_id": 7, "status": "active", "year_min": 2023 },
  "limit": 20
}
```

## PostgreSQL `pgoutput` Logical-Replication CDC

`talonsearch-pg-cdc` speaks PostgreSQL v3 logical replication (`pgoutput` v1, `SCRAM-SHA-256`, `rustls` TLS) with zero database driver dependencies, per-transaction batching, and `UnchangedToast` preservation.

Prerequisites on PostgreSQL: `wal_level = logical`, a `REPLICATION` role with `SELECT` on the mapped table(s), `CREATE PUBLICATION <pub> FOR TABLE <schema.table>`, and an unsigned integer (`BIGINT`/`INT >= 0`) primary key that is globally unique across all tables mapped into the same index (UUID/string PKs and automatic `TRUNCATE` mirroring are not supported; unparseable `tenant_id`/`year` columns and unrecoverable `UnchangedToast` columns fail loudly rather than coercing to `0`/empty). `--sslmode require` enforces TLS certificate verification via `rustls` (pass `--sslrootcert <ca.pem>` for custom CAs or `--sslmode no-verify` for self-signed dev servers). To serve a CDC-owned index over HTTP, run `talonsearchd --read-only-live` or use `openReadOnlyLive` in-process.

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

Run with `--create-slot --backfill` on first launch (`--failover-slot` for PG 17+ Patroni HA slots; optional per-table `index_dir`, `index_schema`, `backfill_where`, `soft_delete_col`/`soft_delete_value` in `mapping.json`; `DATABASE_URL` and `PG*` env vars supported):

```bash
./target/release/talonsearch-pg-cdc \
  --url "$DATABASE_URL" \
  --sslmode require --sslrootcert /etc/ssl/certs/rds-ca.pem \
  --slot talon_slot --publication talon_pub \
  --create-slot --backfill --compact-every 1000 \
  --index-dir ./data --mapping ./mapping.json
```

## MySQL / MariaDB Binlog v4 CDC (`talonsearch-mysql-cdc`)

`talonsearch-mysql-cdc` streams MySQL 5.7/8.x and MariaDB 10.x/11.x row-based binlogs (`binlog_format = ROW`, `binlog_row_image = FULL`) in pure Rust with `mysql_native_password` + `caching_sha2_password` auth, `rustls` TLS, automatic `INFORMATION_SCHEMA` column and `ENUM` label introspection, consistent-snapshot `--backfill`, per-table `index_dir` isolation, soft-delete rules, bounded reconnect backoff, and WAL-synced `binlog.checkpoint` resume (`MYSQL_URL` and `MYSQL_*` env vars supported):

```bash
./target/release/talonsearch-mysql-cdc \
  --url "mysql://cdc_user:secret@127.0.0.1:3306/app?sslmode=prefer" \
  --backfill --compact-every 1000 \
  --index-dir ./data --mapping ./mapping.json
```

## SQLite Loadable Virtual-Table Extension (`talonsearch-sqlite`)

`libtalonsearch_sqlite.{so,dylib,dll}` embeds TalonSearch directly inside SQLite (`sqlite3`, Python `sqlite3`, `bun:sqlite`) with zero runtime dependencies. Supports FTS5-style `WHERE <table> MATCH '...'`, `score`, lazy `snippet`, pushed-down Roaring filters (`tenant_id`, `category`, `status`, `year`, `filter` JSON, `sort_by`), `rowid` point lookups, two-phase transactional `INSERT`/`UPDATE`/`DELETE`, relational `JOIN`s, `talonsearch_version()`, and `mode='ro_live'` `state.shm` sync alongside a writer:

```sql
.load ./target/release/libtalonsearch_sqlite
CREATE VIRTUAL TABLE docs USING talonsearch(path='./data/articles', stemmer='english', min_infix_len=2);
INSERT INTO docs(rowid, tenant_id, category, status, year, code, title, body)
  VALUES (1, 7, 'law', 'active', 2026, 'LAW-1', 'Paid Family Leave', 'Employees qualify for paid family leave.');
SELECT rowid, score, title, snippet FROM docs WHERE docs MATCH 'family leave' AND tenant_id = 7 LIMIT 10;
```

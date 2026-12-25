# TalonSearch Guide

- [Your fields](#your-fields)
- [Adding and changing documents](#adding-and-changing-documents)
- [`talonsearch.json` and the `talonsearch` command](#talonsearchjson-and-the-talonsearch-command)
- [Transports & deployment patterns](#transports--deployment-patterns)
- [Framework handlers](#framework-handlers)
- [HTTP API (`talonsearchd`)](#http-api-talonsearchd)
- [Finding slow searches](#finding-slow-searches)
- [Query syntax & structured JSON](#query-syntax--structured-json)
- [PostgreSQL `pgoutput` CDC](#postgresql-pgoutput-logical-replication-cdc)
- [MySQL / MariaDB Binlog v4 CDC](#mysql--mariadb-binlog-v4-cdc-talonsearch-mysql-cdc)
- [SQLite loadable virtual-table extension](#sqlite-loadable-virtual-table-extension-talonsearch-sqlite)

## Your fields

An index searches three text fields, filters on four, and identifies documents by `id`:

| Engine field | Type                | Role                                                        |
| ------------ | ------------------- | ----------------------------------------------------------- |
| `id`         | integer or string   | Required and unique. Strings need `"id_type": "string"`     |
| `title`      | text                | Searched, counts most (`3.0×`)                              |
| `code`       | text                | Searched (`2.5×`): a SKU, slug or email                     |
| `body`       | text                | Searched (`1.0×`), source of highlighted snippets           |
| `tenant_id`  | integer, 0 to 2³²−1 | Filter and facet: customer, account or workspace            |
| `category`   | text                | Filter and facet: record type                               |
| `status`     | text                | Filter and facet: lifecycle state                           |
| `year`       | integer or ISO date | Range filter, facet and sort. A date is indexed by its year |

Without a mapping, documents use these names directly, and only `id` is required.

### Mapping your names

`fields` maps your names onto the engine's. Searches, filters and returned documents then use yours:

```json
{
  "fields": {
    "id": "uuid",
    "title": "name",
    "body": ["summary", "description"],
    "tenant_id": "account_id",
    "status": "state",
    "year": "created_at"
  },
  "stored": ["price", "summary", "description"],
  "id_type": "string"
}
```

```ts
products.search("@name mug", { filter: { account_id: 7, state: ["active", "new"] } });
```

- **Joining fields:** `title`, `code` and `body` accept a list. The joined text is one field for searching. Results return it as `body` unless every part is also in `stored`; then they return the parts.
- **`stored`:** extra fields, of any JSON type, kept with the document and returned with it. They are not searched or filtered. To search a list of tags, see [searching tags](#searching-tags).
- **`unknown_fields`:** what happens to a field you neither mapped nor stored. `"error"` (the default) rejects the document, `"ignore"` drops the field, `"store"` keeps it.
- **Large integer IDs:** an ID can be any whole number up to 2^64 - 1, but JavaScript rounds those above 9007199254740991, and two documents could then get the same one. The TypeScript clients therefore refuse larger numbers: use `id_type: "string"` and send text. `TalonHttpClient` tells the server with `Content-Type: application/json; numbers=javascript`, and the server makes the check. Send the same from your own JavaScript. Other clients can use all 64 bits, but JavaScript still rounds such IDs when it reads them in results.
- **`id_type: "string"`:** IDs up to 512 bytes. The index keeps a 64-bit hash of each and checks for clashes; two different IDs with the same hash are refused, never mixed up. Sorting by `id_asc` or `id_desc` is not meaningful for these.
- **Text identifiers for customers:** `tenant_id` holds whole numbers. If your account IDs are text, map them to `category` or `status`.
- **Loose types:** digit strings are accepted for numbers, and numbers or booleans for text, because database drivers return both.

- **Clear names:** a filter field cannot read a name the engine uses for a different filter, such as `category` from `tenant_id`. Creating that index is an error.

These settings are fixed when an index is created. Opening it with different ones is an error, so rebuild the index to change them.

### Searching tags

A product with `"tags": ["hiking", "gear"]` is found by `hiking` only if `tags` is part of a searched field. With every part of `body` in `stored`, results return `tags` as the list it was:

```json
{
  "fields": { "body": ["body", "tags"], "category": "kind" },
  "stored": ["price", "body", "tags"]
}
```

| You want to                               | Put the field in                                                        |
| ----------------------------------------- | ----------------------------------------------------------------------- |
| Find documents by its words               | `title`, `code` or `body` in `fields`. It can be a text or a list       |
| Get it back with results, such as a price | `stored`. That alone does not make it searchable                        |
| Filter on it, count it in facets          | `category`, `status`, `tenant_id` or `year` in `fields`. One value each |

### Filtering

Filter with your field name, or with the engine's:

| Filter                                           | Matches                     |
| ------------------------------------------------ | --------------------------- |
| `{ "account_id": 7 }`                            | One value                   |
| `{ "account_id": [7, 8] }`                       | Any of several              |
| `{ "state": { "not": ["draft", "archived"] } }`  | Anything else               |
| `{ "created_at": { "min": 2024, "max": 2026 } }` | A range of years, inclusive |

An empty list matches nothing. Setting the same field twice, through its two names, is an error, and so is a `null` value on an index with your own field names.

**The tenant must have a value when you name it.** A search or sync with `tenant_id`, `tenant_ids` or your own name for it, but without a value, is refused: `undefined`, `null`, `None`, `NaN`, an empty string, or a list with one of these. So `{ "account_id": user.account }` cannot return every customer's documents when `user.account` is missing. Leave the key out to search all of them. In a query string, `account_id=` is refused too, and so is a filter given twice. This does not cover:

- **Other filters.** In JavaScript, one that is `undefined` is left out, so it can be optional. If you keep text identifiers for customers in `category` or `status`, check that you have one before you search.
- **Go.** A nil `TenantID` or `TenantIDs` in `FilterSpec` means that no tenant was given. Check the pointer first, or give the tenant in `Fields`, where a nil value is an error.
- **Your own HTTP requests from JavaScript.** `JSON.stringify` drops a key that is `undefined`, and the server cannot see that. `TalonHttpClient` sends the names it dropped in `unset_filters`, beside `filter`, and the server refuses the search if one of them is the tenant: `{ "q": "mug", "filter": {}, "unset_filters": ["account_id"] }`.

In `authorize`, a missing value for any field is an error too, and so is returning nothing, so a missing session value cannot turn into an unfiltered search. The caller then gets a general 500, and `console.error` gets the reason; the same happens when `authorize` throws, or returns a field that the index does not have. Return `{}` where a caller may search everything.

### `IndexSchema` (`schema.json`)

```json
{
  "stemmer": "english",
  "weight_title": 3.0,
  "weight_code": 2.5,
  "weight_body": 1.0,
  "docstore_block_size": 8,
  "synonyms": [["writeup", "warning", "disciplinary"]]
}
```

- `fields`, `stored`, `id_type`, `unknown_fields`: see [Your fields](#your-fields).
- `"stemmer"`: `"english"` (default), `"none"` (recommended for exact SKU/username/admin indexes), or any of 18 Snowball languages (`arabic`, `danish`, `dutch`, `english`, `finnish`, `french`, `german`, `greek`, `hungarian`, `italian`, `norwegian`, `portuguese`, `romanian`, `russian`, `spanish`, `swedish`, `tamil`, `turkish`).
- `"docstore_block_size"`: `4`, `8` (default), or `16` docs per compressed Zstd block to trade snippet/`getDoc` decode latency against disk size.

## Adding and changing documents

| Call                  | HTTP                                         | Notes                                               |
| --------------------- | -------------------------------------------- | --------------------------------------------------- |
| `upsert(docs)`        | `POST /indexes/:name/documents`              | Replaces the whole document                         |
| `update(id, changes)` | `PATCH /indexes/:name/documents/:id`         | Changes only what you send; `null` clears a field   |
| `update(docs)`        | `PATCH /indexes/:name/documents`             | Each document carries its ID; returns `missing` IDs |
| `delete(ids)`         | `DELETE /indexes/:name/documents`            | Ignores IDs that are not stored                     |
| `sync(docs)`          | `PUT /indexes/:name/documents`, or a session | Afterwards the index holds exactly these documents  |

- **Many documents:** pass a list or anything you can loop over, such as a generator over a database cursor. TypeScript over HTTP also takes async iterables; Go takes slices, and `BeginSync` for streaming. Large inputs are sent in batches. Each batch is written completely or not at all.
- **You don't choose a write path:** small batches go through the write-ahead log and large ones become an index segment directly. `flush`, `compact` and `ingestSegment` exist for benchmarks and special cases.
- **Writes that must survive a power loss:** a finished write survives a crash of the program, but a power loss can undo the last few seconds. Call `persist()` (Go: `Persist`) after a write that matters. It returns once everything written before it is on disk. Calls that arrive together share one disk sync, and other writes and searches go on meanwhile. `sync` does this on its own when it finishes.
- **Updating a joined field:** to change one part, send every part, or list the parts in `stored` so the engine can rebuild the text.

### The calls in each language

| Operation               | TypeScript                      | Python                          | PHP                                 | Go                                                     |
| ----------------------- | ------------------------------- | ------------------------------- | ----------------------------------- | ------------------------------------------------------ |
| Open or create          | `openOrCreate(dir, { schema })` | `open_or_create(dir, schema=…)` | `openOrCreate($dir, $schema)`       | `OpenOrCreateNative(dir, &NativeOptions{Schema: …})`   |
| Build from a file       | `buildAndOpen(file, dir, {…})`  | `build_and_open(file, dir, …)`  | `buildAndOpen($file, $dir, …)`      | `BuildAndOpenNative(file, dir, &NativeOptions{…})`     |
| Open from the config    | `fromConfig(name)`              | `from_config(name)`             | `fromConfig($name)`                 | `OpenFromConfig(name, "talonsearch.json")`             |
| The same, for reading   | `{ readOnly: true }`            | `read_only=True`                | `readOnly: true`                    | `OpenReadOnlyFromConfig(name, "talonsearch.json")`     |
| Update one              | `update(id, changes)`           | `update(id, changes)`           | `update($id, $changes)`             | `Update(id, changes)`                                  |
| Update many             | `update(docs)`                  | `update(docs)`                  | `update($docs)`                     | `UpdateMany(docs)`                                     |
| Sync                    | `sync(docs)`                    | `sync(docs)`                    | `sync($docs)`                       | `Sync(docs, nil)`                                      |
| Sync one customer       | `{ filter: {…} }`               | `filter={…}`                    | `filter: […]`                       | `&SyncOptions{Filter: &FilterSpec{…}}`                 |
| Let a sync empty it     | `{ allowEmpty: true }`          | `allow_empty=True`              | `allowEmpty: true`                  | `&SyncOptions{AllowEmpty: true}`                       |
| Count facets            | `{ need_facets: true }`         | `need_facets=True`              | `['need_facets' => true]`           | `&SearchOptions{NeedFacets: true}`                     |
| Filter on your own name | `{ filter: { account_id: 7 } }` | `filter={"account_id": 7}`      | `['filter' => ['account_id' => 7]]` | `&FilterSpec{Fields: map[string]any{"account_id": 7}}` |

Over HTTP the calls that write or search are the same, with the index name first, and in Go a context before it. In TypeScript, `client.index(name)` leaves out the name.

### Making an index match its source

```ts
const report = await products.sync(allRows()); // { written: 12, unchanged: 48210, deleted: 3 }
```

The same from a file or a database, or over HTTP:

| The documents are in           | Use                                                                                                      | To let it empty the index |
| ------------------------------ | -------------------------------------------------------------------------------------------------------- | ------------------------- |
| Your program                   | `sync(docs)`                                                                                             | `allowEmpty`              |
| A file                         | `talonsearch import <index> <file> --replace`                                                            | `--allow-empty`           |
| A PostgreSQL or MySQL database | `talonsearch sync <index>`, for an index with a [`source`](#talonsearchjson-and-the-talonsearch-command) | `--allow-empty`           |
| An HTTP request                | `PUT /indexes/:name/documents`, or a session                                                             | `allow_empty`             |

- Unchanged documents are skipped, so running it often is cheap.
- Nothing is deleted until every document has arrived. If the source fails partway, the old documents stay.
- An empty source is refused unless you pass `allowEmpty`, because it usually means a broken query.
- `filter` limits what may be deleted: `sync(rows, { filter: { account_id: 7 } })` replaces one customer's documents. Every document sent must match the filter.
- If something else writes or deletes a document during a sync, that newer version wins.
- A sync limited by `filter` cannot replace a document that belongs outside it.

Over plain HTTP, small sets fit in one `PUT` (up to 64 MiB). For more, open a session: `POST /indexes/:name/sync`, then `POST /indexes/:name/sync/:id` for each batch, then `POST /indexes/:name/sync/:id/commit`. An index has one open session; starting another replaces it.

## `talonsearch.json` and the `talonsearch` command

One file describes every index, and each client can open it too.

```json
{
  "data_dir": "./talonsearch-data",
  "http": "127.0.0.1:7700",
  "indexes": {
    "products": {
      "fields": { "title": "name", "body": ["summary", "description"] },
      "stored": ["price"],
      "source": { "url": "$DATABASE_URL", "table": "products", "soft_delete": "deleted_at" }
    },
    "orders": {
      "fields": { "title": "customer_name", "code": "reference" },
      "source": {
        "url": "$DATABASE_URL",
        "query": "SELECT o.id, o.reference, c.name AS customer_name FROM orders o JOIN customers c ON c.id = o.customer_id",
        "every": "5m"
      }
    }
  }
}
```

| Command                              | What it does                                                                         |
| ------------------------------------ | ------------------------------------------------------------------------------------ |
| `talonsearch init [table...]`        | Drafts the file, from the database in `--url` or `$DATABASE_URL` when there is one   |
| `talonsearch check [index...]`       | Shows three rows from each source as they would be indexed. Writes nothing           |
| `talonsearch import <index> <file>`  | Loads `.jsonl`, `.json` or `.csv`. `--replace` also deletes documents the file lacks |
| `talonsearch sync [index...]`        | Makes indexes match their sources once. `--rebuild` applies changed settings         |
| `talonsearch serve`                  | Creates the indexes, keeps sources in sync, and serves HTTP                          |
| `talonsearch search <index> <query>` | Runs one search. `--request <file>` takes a whole one as JSON                        |

Results are JSON on stdout and messages go to stderr. A command that fails exits with status 1. `talonsearch <command> --help` explains one command, with an example.

**Search with filters, facets and the rest:** `--request` reads the body of `POST /indexes/<index>/search` from a file, or from standard input with `-`. Names, defaults, results and errors are those of the server, but no server has to run. It takes the place of the query and of `--limit`; giving both is an error.

```bash
echo '{"q":"mug","filter":{"status":"active"},"limit":5}' | talonsearch search products --request -
```

**CSV:** the first line names the fields, and an empty cell means no value. CSV has no types, so a stored field comes back as text: `12.34` becomes `"12.34"`. Use JSONL to keep numbers, booleans and lists. IDs and mapped fields such as `year` are read as numbers where they need to be.

**Settings:** `data_dir` (relative to the file), `http` (`"none"` for no TCP), `http_unix`, `cors_origin`, `slow_ms` and `slow_words` ([slow searches](#finding-slow-searches)), and `indexes`. Each index takes any [schema setting](#indexschema-schemajson) and an optional `source`. A text setting or a source `url` starting with `$` is read from the environment, so passwords stay out of the file.

**Sources:**

| Setting               | Meaning                                                                                      |
| --------------------- | -------------------------------------------------------------------------------------------- |
| `url`                 | `postgres://`, `mysql://` or `mariadb://`                                                    |
| `table`               | Follows the table: each commit reaches the index as it happens                               |
| `query`               | Any `SELECT`, for joins and computed columns. Run again every 15 minutes, or as `every` says |
| `every`               | `30s`, `15m`, `6h` or `1d`. With `table`, re-reads it on a timer instead of following it     |
| `soft_delete`         | A column marking deleted rows: any value except NULL, empty, `0`, `false` or `no`            |
| `slot`, `publication` | PostgreSQL names to use, both `talonsearch` by default. Give each server its own `slot`      |

Following a table needs logical replication. On PostgreSQL that is `wal_level = logical` and a role with `REPLICATION`; `serve` creates the slot and the publication. A slot makes PostgreSQL keep changes until they are read, so drop it (`SELECT pg_drop_replication_slot('talonsearch')`) if you stop using it. On MySQL and MariaDB it is `binlog_format = ROW`, `binlog_row_image = FULL`, and `REPLICATION SLAVE` and `REPLICATION CLIENT` rights. With neither, set `every`.

When the columns of a followed MySQL or MariaDB table change, `serve` notices a row that no longer fits them and reads the tables of its group again. It cannot notice every change, such as one column in the place of another of the same type, and `ALTER TABLE` does not send the rows it changes. So when you replace, rename or move a column that is indexed: stop `serve`, change the table, delete the `.mysql-*.checkpoint` files in `data_dir`, and start `serve`, which then reads the tables again.

`serve` refuses HTTP writes to an index that has a `source`, because the database would overwrite them. While the database is unreachable, `serve` keeps answering from its last copy, retries at least every 30 seconds, and lists the index under `stale` in `GET /health`. It exits only when waiting cannot help, such as a missing table, or when an index has never held its whole table, which `serve` or `talonsearch sync` must have read once; run it under a supervisor that restarts it. Until an index has once held everything its source has, searches of it over HTTP get `503` with the code `index_filling`; that also goes for the time after the config names another table, query, database, login or server address. A timed source that fails partway changes nothing and tries again. (An index's first fill, and a round that changes more than 512 MB of documents, write as they read.) Database sessions that read a source are read-only.

### Backing up and restoring

```bash
talonsearch backup /backups --keep 48          # every index in the config, or name some
talonsearch list-backups /backups              # what is there
talonsearch restore products /backups          # the newest; add --at 2026-12-22T17:00 for an older one
```

- **`backup` works while the index is being served.** It saves one moment, and writes and searches go on. Run it from cron or a systemd timer as often as you like: most files of an index never change, and those are stored once. If one index cannot be saved, the others still are, and the exit code is 1.
- **Files are compressed** with zstd, except those that it makes less than a tenth smaller. 10,000,000 generated documents take 1.2 GiB instead of 1.7, and 297,587 real texts 186 MiB instead of 198, as the texts are compressed in the index already. The first backup of the larger one takes about 5 seconds and 7 of processor time, and one after a few writes less than 0.1. `backup` compresses on a quarter of the processor's threads, but at most four, and reads on one more; the rest stay free for searches. `zstd -d` reads the files too.
- **Three sizes.** `bytes` is the size of the index, which `restore` needs on the disk. `stored_bytes` is what the files of that backup take in the directory, with those that other backups share. `new_bytes` is what this run of `backup` added.
- **Every backup has all it needs.** `--keep 48` deletes those older than the newest 48 of each index, and then the files that none of the others has. It never deletes a file it did not write, and `backup` refuses a directory with other files in it. Backups of an index without documents do not count, and `--keep` deletes nothing when one is made, so a server that lost its disk and started again with an empty index does not push out the good ones. In that case, `restore` needs `--at` with the time of a good one, as the newest is empty. `--keep` cannot tell when an index is only partly filled again.
- **Damage is found.** About once a day, `backup` reads again the stored files that the index still has, and replaces those that have changed. `restore` checks every file against the SHA-256 it had in the index.
- **`restore` leaves the index alone until the copy is whole** and opens. An existing index is only replaced with `--force`. Stop `serve` first: the index must not be open for writing. When `serve` starts again, an index that follows a table reads it again to catch up. Until the database can be reached, it answers from the restored copy, if that copy ever held the whole table. A program that has it open for reading keeps the old files until it opens the index again. On Linux and macOS only the user that runs `restore` can read the new index, whatever the access rights of the one before. The config must have the settings the index had, such as `stemmer`.
- **Keep the directory on another machine or disk.** It can be a network mount, or a copy made with a tool such as `rclone` or `rsync`. Make such a copy while no `backup` runs. The files hold your documents and are not encrypted. On Linux and macOS only the user that runs `backup` can read them; on Windows they get the rights of the directory you choose.

To keep a copy in an S3 bucket or another cloud storage, set up a remote in [rclone](https://rclone.org) and run this script from cron or a timer:

```bash
set -e
talonsearch backup /backups --keep 48
rclone copy /backups/files remote:my-bucket/search/files       # new files first,
rclone sync /backups/indexes remote:my-bucket/search/indexes   # then the lists that name them,
rclone sync /backups/files remote:my-bucket/search/files       # and last, delete what no list names
```

In this order, a run that is stopped halfway leaves no backup in the bucket without its files, and the next run finishes it. To restore, copy it back with `rclone copy remote:my-bucket/search /restored` and run `talonsearch restore products /restored`.

An interrupted backup is not listed, and the next run continues with what it had copied. Times are in UTC. A later version of TalonSearch can read these backups; an earlier one refuses those it does not know.

### Several search servers

Run `talonsearch serve` on each server, following the same database, and put a load balancer in front. Each keeps a full copy, so the others go on answering when one stops. They can differ for the moment a change takes to arrive. With a table on PostgreSQL, give each server its own `slot`; a `query` or `every` source needs nothing extra.

**When the database fails over:** point `url` at an address that always leads to the primary, such as a local HAProxy. `serve` waits until a primary answers, then checks whether its saved position still means something there. If it does, `serve` continues where it was. If not, it reads the tables again and keeps answering meanwhile. It also does that when the failover lost changes the index already had, so results match the database again.

To continue without reading the tables again, PostgreSQL 17 or later must copy the slots to its standbys. `serve` already marks its slots for that. The servers need:

| Setting                                 | Where                                                                                                                        |
| --------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `wal_level = logical`                   | Every server                                                                                                                 |
| `sync_replication_slots = on`           | Standbys                                                                                                                     |
| `hot_standby_feedback = on`             | Standbys                                                                                                                     |
| `primary_slot_name`                     | Standbys. Patroni sets it when `use_slots` is on                                                                             |
| `dbname` in `primary_conninfo`          | Standbys                                                                                                                     |
| `synchronized_standby_slots` (optional) | Primary: never send a change to search servers before the standbys have it. A listed standby that is down stops live updates |

Check it on a standby: `SELECT slot_name, synced, temporary FROM pg_replication_slots` should show each slot with `synced` true and `temporary` false. After a failover, the old primary comes back with its own copy of the slots, which blocks copying until they are dropped there. Patroni 4.1 leaves that to you:

```sql
SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots
WHERE pg_is_in_recovery() AND slot_type = 'logical' AND failover AND NOT synced AND NOT active;
```

MySQL and MariaDB give each server its own change log positions, so `serve` always reads the tables again after a failover there.

**Opening an index from the file in your process:**

| Language   | Call                                                         |
| ---------- | ------------------------------------------------------------ |
| TypeScript | `TalonNativeIndex.fromConfig("products")`                    |
| Python     | `TalonNativeIndex.from_config("products")`                   |
| PHP        | `TalonNativeIndex::fromConfig('products')`                   |
| Go         | `talonsearch.OpenFromConfig("products", "talonsearch.json")` |

One process writes to an index at a time. Beside a running `serve`, open it read-only (`readOnly: true`, `read_only=True`, or Go's `OpenReadOnlyFromConfig`).

## Transports & deployment patterns

TalonSearch exposes one consistent typed API across three TypeScript entrypoints (plus zero-dep clients for [Python](../packages/python/README.md), [PHP](../packages/php/README.md), and [Go](../packages/go/README.md)):

1. **Universal HTTP / Unix Domain Socket (`talonsearch`, zero native deps):**
   Connects to `talonsearchd` via standard `fetch` (`http://127.0.0.1:7700` or `{ baseUrl: "http://localhost", unix: "/tmp/talonsearch.sock" }` on Bun). Works on Node.js >=22.12, Bun, Deno, Cloudflare Workers, and browsers.
2. **Framework HTTP Handlers (`talonsearch/handler`, zero deps):**
   - `createTalonHandler(backend, opts?)` → standard Web Fetch `(req: Request) => Promise<Response>` for Hono, Elysia, `Bun.serve`, Deno, Workers, Next.js App Router, SvelteKit, Remix / React Router, Astro, and Nitro.
   - `createTalonNodeHandler(backend, opts?)` → Node `(req, res)` wrapper for Express, Fastify, Koa, and `node:http`.
   - Callers can filter on the engine's field names. List your own in `filterFields` to allow them too.
   - Both accept either a `TalonNativeIndex` or `{ client: TalonHttpClient, index: "articles" }` and support an `authorize(req, ctx)` hook that injects/overrides server-side ACL filters (e.g. `tenant_id`, or your own field name).
3. **Embedded & Hybrid Live Reader (`talonsearch/native`, Bun + Node.js):**
   Uses a static `"bun"` export condition (`bun:ffi`, zero dynamic `require()` so Bun `--compile --trim` bundles cleanly) on Bun and zero-dependency Node-API (`process.dlopen`) on Node.js. Standard queries (`limit <= 256`, `offset === 0`, no facets/snippets/`include_docs`) run over the zero-JSON binary fast path (`talon_search_fast`). Use `TalonNativeIndex.openReadOnlyLive("./data/articles")` alongside a single writer (`talonsearchd` or CDC, enforced by `writer.lock`) for atomic `state.shm` live sync with zero sockets.

## Framework handlers

### Hono / Elysia / Bun.serve / Next.js App Router (Web Fetch)

```ts
import { createTalonHandler } from "talonsearch/handler";
import { TalonHttpClient } from "talonsearch";
import { readSession } from "./session"; // your own

const client = new TalonHttpClient({ baseUrl: "http://127.0.0.1:7700" });

export const searchHandler = createTalonHandler(
  { client, index: "articles" },
  {
    maxLimit: 50,
    async authorize(req) {
      // The tenant comes from a session that you have checked, never from what the caller sends.
      const session = await readSession(req.headers.get("cookie"));
      if (!session) {
        return new Response(JSON.stringify({ ok: false, error: "unauthorized" }), { status: 401 });
      }
      return { tenant_id: session.tenantId, status: "active" };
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

- **No built-in authentication:** `talonsearchd` binds `127.0.0.1` by default and exposes index/document write routes without auth. Keep it on loopback or a local Unix socket, or put `talonsearch/handler` or an authenticated reverse proxy in front ([SECURITY.md](../SECURITY.md)).
- Start with `--read-only-live` (`TALONSEARCH_READ_ONLY_LIVE=1`) when serving an index directory owned by `talonsearch-pg-cdc` or `talonsearch-mysql-cdc` (avoids `writer.lock` conflict and syncs live via `state.shm`).
- HTTP limits: `64 MiB` max body, `64 KiB` max headers, `60 s` total read deadline, `30 s` write timeout, up to `10,000` concurrent idle keep-alive sockets on Unix (`1,024` on Windows); `Transfer-Encoding: chunked` returns `501` (send `Content-Length`). Error JSON always includes `{"ok":false,"code":"<machine_code>","error":"<message>"}`.

`need_exact_total`, `need_facets` and `enable_proximity_boost` have the same names in a query string and in a JSON body. The short forms `exact_total`, `facets` and `proximity` work only in a query string.

| Method & Route                             | Purpose                                                                                                                                                                                                                                                                                                                                                                        |
| ------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `GET /`                                    | Service name, version, and supported route list                                                                                                                                                                                                                                                                                                                                |
| `GET /health`                              | Version and loaded indexes; `stale` names any that may be behind their database                                                                                                                                                                                                                                                                                                |
| `GET /metrics`                             | Totals for Prometheus                                                                                                                                                                                                                                                                                                                                                          |
| `GET /slow`                                | The last searches that were slow                                                                                                                                                                                                                                                                                                                                               |
| `GET /indexes`                             | Sorted list of index names                                                                                                                                                                                                                                                                                                                                                     |
| `POST /indexes/:name`                      | Create empty index or build from `jsonl_path` (`409` if exists; requires `--allow-local-import` for `jsonl_path`)                                                                                                                                                                                                                                                              |
| `DELETE /indexes/:name`                    | Unload and remove an index directory                                                                                                                                                                                                                                                                                                                                           |
| `GET /indexes/:name/stats`                 | `documents` that a search can find, the schema, `meta` and `segment_count` of the segments, and `l0_docs` still in memory                                                                                                                                                                                                                                                      |
| `GET /indexes/:name/search?q=...&limit=20` | Query-string search (`offset`, `tenant_id`, `status`, `category`, `year_min`, `year_max`, `sort_by`, `need_exact_total`, `need_facets`, `enable_proximity_boost`, `highlight_body`, `highlight_pre`, `highlight_post`, `snippet_chars`, `include_docs`, `explain`, `profile`, `correct_typos`, `suggest_spelling`, `w_title`, `w_code`, `w_body`)                              |
| `POST /indexes/:name/search`               | JSON search (`{ "q": "..." }` or structured `{ "query": { "kind": "..." } }`, supports `filter`, `exclude_terms`, `field_weights`, `sort_by`, `limit`, `offset`, `need_exact_total`, `need_facets`, `enable_proximity_boost`, `include_docs`, `highlight_body`, `highlight_pre`, `highlight_post`, `snippet_chars`, `explain`, `profile`, `correct_typos`, `suggest_spelling`) |
| `POST /indexes/:name/msearch`              | Batch up to 128 searches in one round-trip (`{ "requests": [...] }` or bare JSON array; parallelized via Rayon when `>= 4`)                                                                                                                                                                                                                                                    |
| `GET /indexes/:name/complete?q=...`        | Complete the last word (`limit`, `tenant_id`, `status`, `category`, `year_min`, `year_max`), or `POST` with `{ "q": "...", "limit": 5, "filter": {...} }`                                                                                                                                                                                                                      |
| `POST /indexes/:name/documents`            | Add or replace: one JSON object, a JSON array, or NDJSON                                                                                                                                                                                                                                                                                                                       |
| `PATCH /indexes/:name/documents`           | Change only the fields sent, for one or many documents. Returns `missing` IDs                                                                                                                                                                                                                                                                                                  |
| `PATCH /indexes/:name/documents/:id`       | The same for one document (`404` if missing)                                                                                                                                                                                                                                                                                                                                   |
| `PUT /indexes/:name/documents`             | Make the index hold exactly these documents (`?allow_empty=true` to clear it)                                                                                                                                                                                                                                                                                                  |
| `POST /indexes/:name/sync`                 | Start a sync session (optional `{ "filter": {...} }`); returns `sync_id`                                                                                                                                                                                                                                                                                                       |
| `POST /indexes/:name/sync/:id`             | Send a batch of documents to the session                                                                                                                                                                                                                                                                                                                                       |
| `POST /indexes/:name/sync/:id/commit`      | Delete what was not sent and finish (optional `{ "allow_empty": true }`)                                                                                                                                                                                                                                                                                                       |
| `DELETE /indexes/:name/sync/:id`           | Abandon the session; nothing is deleted                                                                                                                                                                                                                                                                                                                                        |
| `POST /indexes/:name/documents/get`        | Batch fetch stored documents (`{ "ids": [1, 2] }` or bare array)                                                                                                                                                                                                                                                                                                               |
| `DELETE /indexes/:name/documents`          | Batch delete documents by ID (`{ "ids": [1, 2] }` or bare array)                                                                                                                                                                                                                                                                                                               |
| `GET /indexes/:name/documents/:id`         | Fetch one stored document by ID (`404` if missing or deleted)                                                                                                                                                                                                                                                                                                                  |
| `DELETE /indexes/:name/documents/:id`      | Delete one document by ID                                                                                                                                                                                                                                                                                                                                                      |
| `POST /indexes/:name/persist`              | Return once every write that finished before the call survives a power loss                                                                                                                                                                                                                                                                                                    |
| `POST /indexes/:name/flush`                | Flush L0 memtable into a new immutable sorted segment in `O(N_L0)` time (optional `{ "threads": N }`)                                                                                                                                                                                                                                                                          |
| `POST /indexes/:name/compact`              | Compact all segments + L0 WAL into wave-bounded segments (one segment up to `400,000` docs, multiple `400,000`-doc waves above that; optional `{ "threads": N }`)                                                                                                                                                                                                              |

`POST` searches also take the short names that `GET` has for three options: `exact_total`, `facets` and `proximity`.

## Search features

- **Ranked multi-field search:** BM25F scoring with index-time and query-time `field_weights`, `3×` title-weighted proximity, and `2.5×` title-phrase boosts.
- **Query operators:** default OR with proximity, explicit `AND`, exclusion (`-term` / `NOT`), field scopes (`@title`, `@code`, `@body`, `@(title,code)`), and match-all (`""` / `*`).
- **Phrases, prefixes, substrings, and typos:** exact and slop phrases (`"a b"~3`), prefix (`pol*`), single and multi-term infix (`*sub*`, `*ab*|*cd*`, `*ab* *cd*`), edit-distance 1–2 fuzzy (`term~1`), correction of misspelled words (`correct_typos: true`), and "Did you mean" (`suggest_spelling: true`).
- **18 stemmer languages + synonyms:** Snowball stemmers for European, Arabic, Tamil, and Turkish languages, plus `"none"` for exact SKU/admin matching and query-time synonyms.
- **Fast filters, facets, and sorting:** `tenant_id` / `tenant_ids`, `status` / `statuses` / `exclude_statuses`, `category` / `categories` / `exclude_categories`, `year_min` / `year_max`, facet counts, and `relevance` / `year_*` / `id_*` sorting.
- **Snippets, hydration, and explanations:** multi-term cluster snippets (`highlight_body: true`), one-round-trip `include_docs: true`, pagination (`offset`, `need_exact_total`), and `explain: true` score breakdowns.
- **Live durability:** single-writer `writer.lock`, WAL updates, flushes and merges in the background, and zero-IPC shared-memory live reads.

### Finding related documents

For a "related articles" list, search for the words that a document uses most, without the common words of its language:

```ts
const COMMON = new Set(
  "a about after all also an and any are as at be because been before but by can could did do does for from had has have he her here him his how if in into is it its just like many may me more most my new no not now of on one only or other our out over said she should so some such than that the their them then there these they this those through to under up use used using very was we were what when where which who why will with would you your".split(
    " ",
  ),
);

function related(id: number, filter: { tenant_id?: number } = {}) {
  const doc = index.getDoc(id);
  if (!doc || (filter.tenant_id !== undefined && doc.tenant_id !== filter.tenant_id)) {
    return [];
  }
  const counts = new Map<string, number>();
  // The words of the title count three times.
  const text = `${`${doc.title ?? ""} `.repeat(3)}${doc.body ?? ""}`.toLowerCase();
  for (const word of text.split(/[^\p{L}\p{N}]+/u)) {
    if (word.length > 2 && !COMMON.has(word)) {
      counts.set(word, (counts.get(word) ?? 0) + 1);
    }
  }
  const terms = [...counts].sort((a, b) => b[1] - a[1]).slice(0, 25);
  if (terms.length === 0) {
    return [];
  }
  const { hits } = index.searchStructured({
    query: { kind: "terms", terms: terms.map(([word]) => word), require_all: false },
    filter,
    limit: 6,
  });
  // The document itself is usually the first.
  return hits.filter((hit) => hit.id !== id).slice(0, 5);
}
```

If customers share the index, always pass the `tenant_id`, as in every search. The function also returns nothing for a document of another customer.

## Finding slow searches

1. `GET /slow` lists the last 128 searches that took 100 ms or longer, newest first: when, which index, how long, the kind of query, how many words, which filters and options. Change the limit with `--slow-ms` (`TALONSEARCH_SLOW_MS`) of `talonsearchd`, or turn it off with `--slow-ms none`. `talonsearch serve` reads `slow_ms` (a number, or `"none"`) and `slow_words` (`true` or `false`) from `talonsearch.json` instead.
2. Run such a search again with `profile: true` to see where the time goes.
3. `GET /metrics` gives totals in the format of Prometheus: search times by index and kind of query, refused searches, documents, segments, documents still in memory, and how often background work ran and failed.

What people searched for is left out of `GET /slow`, because it can be personal data. `--slow-words` (`TALONSEARCH_SLOW_WORDS=1`) keeps the first 2,048 bytes of each query. Neither route needs a login, like the rest of the server, so do not expose them. Both start empty when the server starts.

| Metric                                                                   | Meaning                                                                                                                   |
| ------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------- |
| `talonsearch_search_seconds`                                             | Time per search, as a histogram by `index` and `kind`                                                                     |
| `talonsearch_refused_searches_total`                                     | Searches answered with `400`: malformed, or over a limit                                                                  |
| `talonsearch_documents`, `talonsearch_segments`                          | Documents that can be found, and segments on disk                                                                         |
| `talonsearch_memory_documents`                                           | Documents in memory, not yet in a segment                                                                                 |
| `talonsearch_background_runs_total`, `_seconds_total`, `_failures_total` | Background flushes and merges, by `index` and `job`. Failures that keep rising mean the disk is full or cannot be written |
| `talonsearch_index_stale`                                                | `1` while an index filled from a database may be behind it                                                                |
| `talonsearch_connections`, `talonsearch_build_info`                      | Open connections, and the running version and its `zstd` (`bun` or `c`)                                                   |

## Query syntax & structured JSON

String syntax (`q`):

- **Keyword / OR (with title-weighted proximity boost):** `family | leave` or `family OR leave`
- **Boolean AND & exclusion:** `overtime AND california`, `family -overtime`, `policy NOT draft`
- **Field scope prefix:** `@title ...`, `@code ...`, `@body ...`, `@(title,code) ...`
- **Exact & slop phrase:** `"paid family leave"`, `"family leave"~3` (max slop `32`)
- **Prefix wildcard:** `pol*` or `@title pol*` (supports `highlight_body: true`). It stands for every word that starts with it. One letter can be slow in an index with very many different words, such as codes: about 150 ms for `1*` over 1.1 million codes in 10 million documents
- **Substring infix (`len >= 2`):** `*ueen*`, `@(title,code) *ueen*`, multi-term infix OR (`*overtime*|*wage*` / `*ab* OR *cd*`), and multi-term infix AND (`*health* *care*` / `*ab* AND *cd*`) with optional `-exclude`
- **Every form of a matching word:** a prefix, substring or typo finds a word with every form of it, as a search without them does: `leavin*`, `*eaving*` and `leavinx~1` match `leaving`, so they also find documents that only have `leave`. One document with `leaving` anywhere in the index is enough for that, also one outside your filter. In a search of `@title` or `@code`, that document must have it in its title or code. `"stemmer": "none"` turns that off. So customers who share an index can sometimes tell that another one uses a certain word, though never see a document outside their filter. Give customers who must not learn even that an index each
- **Fuzzy edit distance (`1..=2`):** `atendance~1` or `~atendance` (UTF-8 byte distance, max 63 bytes).
- **Match-all (filter / facet / sort only):** `""` or `*`

`correct_typos: true` corrects misspelled words in a plain search, such as `atendance policy`. It is off unless a search asks for it.

- **Which words:** those that no document in the index has, with at least six letters, all of them from a to z. Words with digits or accents, quoted phrases, excluded words, prefixes, substrings, `word~1` and words with synonyms stay as typed.
- **What a word is taken for:** a word one edit away, or two for words of eight letters or more, that starts with the same letter. Of several, the other words of the search choose: the one that shares more documents with them than chance would give. If none shares a document with them, the word stays as typed. A word on its own is taken for the most common one.
- **With a filter,** only documents that it allows count, and the word is one that such a document has, spelled as there. So customers who share an index never see a word that only others have.
- **Show it on the page.** The response names each corrected word: `"corrected": [{ "word": "atendance", "taken_for": "attendance" }]`. Write "Showing results for attendance", and offer the search as typed, without the option. Without a correction there is no `corrected`.
- **When not to use it:** where people search for names, product names or product codes. A right name that is missing from the index can be taken for a word that looks like it. In our test with 7,605 questions and claims that people wrote, 80 were corrected, 14 of them wrongly, about 1 in 6. We chose the rules about the first letter and the length of a word on these same searches, so the share can be higher on yours.
- **Limits:** the first three misspelled words of a search are corrected, and choosing takes at most 100 short searches of one or two words, however long the search is. Where that is not enough, a word stays as typed.
- **Cost:** a search without the option costs the same as before. A corrected one looks at several words more: on 10,000,000 documents it took 1.5 to 1.7 times as long as the same search spelled right. The first correction for each first letter also reads that part of the word list: 6 ms and 3 to 13 MiB of memory there, and 2 ms and 3 MiB on 290,000 forum posts.
- Customers who share an index can sometimes tell that another one uses a certain word, because it is then not corrected.

`suggest_spelling: true` leaves the search and its results as they are, and says how it would be spelled right: "Did you mean". It is off unless a search asks for it.

- **The answer has `did_you_mean`:** the whole search as text with the misspelled words replaced, such as `"@title attendance policy -draft"` for `@title atendance policy -draft`. Everything else stays as typed. Search for it with the same filter and options when someone picks it. Without a suggestion there is no `did_you_mean`.
- **Which words:** the same as for `correct_typos`, with the same limits. A search with both options is refused.
- **With a filter,** the suggestion too only has words of documents that the filter allows, spelled as there. As with `correct_typos`, a word that only another customer has is not taken for misspelled.
- **Which one to use:** `correct_typos` helps people at once, and is sometimes wrong. A wrong suggestion only takes up a line, so `suggest_spelling` also fits where people search for names or product codes.
- **A structured search** gets its suggestion as text too: `{ "kind": "terms", "terms": ["atendance", "policy"], "field_mask": "title" }` gives `@title attendance policy`. It gets none when no text would stand for its words, such as one with a space in it.
- **Cost:** a search without the option costs the same as before, and one with nothing to suggest hardly more. With a misspelled word, looking for the right one adds to the search as typed: for searches of two and of four words 0.1 and 0.2 ms on 290,000 forum posts, 0.5 and 1.3 ms on 200,000 generated documents, and 22 and 59 ms on 10,000,000. For one customer among many it was 1.6 ms there.
- **How good it is:** in searches made from three collections of texts, each with one misspelled word, the right document was among the first ten for 84, 52 and 84 of 100 as typed, and for 97, 70 and 96 when the suggestion was followed.

`profile: true` shows why a search is slow. The response then has a `profile` with the milliseconds spent in each stage and, for each segment, its time, matches and blocks read. `prepare_ms` is high when words were corrected or a spelling suggested, and when a prefix, substring or typo stands for many words (with one segment and nothing in memory, that time is in the segment), `segments_ms` when words are common, `memory_ms` when many documents were just written, and `finish_ms` when a page has many documents or snippets. `talonsearch/handler` does not accept `profile`, so your visitors cannot ask for it. On an index with a field of your own named `profile`, send it in a `POST` body: in a query string it filters on that field.

One search can have up to `1,024` words or substrings, excluded words included. A phrase can have up to `256` words, and up to `64` substrings can be required together. A larger search is refused with an error that names the limit: HTTP answers `400` with the code `invalid_query`. A highlight tag can have up to `1,024` bytes.

Options & semantics:

- `field_weights: { title, code, body }` overrides index-time weights at query time. A match only in fields of weight 0 does not count. It is slower, as it reads the position of each word: a quoted phrase in 2.3 million of 10 million documents took 9 ms instead of 0.1.
- `sort_by`: `"relevance" | "year_desc" | "year_asc" | "id_asc" | "id_desc"`.
- `total_hits` defaults to early-terminated counts unless `need_exact_total: true`.
- Empty inclusion filter arrays (`tenant_ids: []`, `statuses: []`, `categories: []`) fail closed with `0` hits. `tenant_id: 0`, `year: 0`, and empty `status`/`category` match literally in filters and sorts while being omitted from facet buckets.
- Nested parentheses and mixed compound clauses (e.g. `"phrase" AND term`) are not supported; non-alphanumeric punctuation splits tokens.
- Snippets (`highlight_body: true`) highlight `terms` (centered on the densest multi-term cluster wrapping all matched terms), `phrase`, `prefix`, and `infix`/`infix_terms` queries with `<mark>...</mark>` by default (customizable via `highlight_pre`, `highlight_post`, `snippet_chars`; falls back to `title`/`code` when `body` has no match). Escape or sanitize snippets before inserting as raw HTML.

Structured JSON (`query.kind` is lowercase `"terms" | "phrase" | "prefix" | "infix" | "infix_terms" | "fuzzy" | "match_all"`):

```json
{
  "query": { "kind": "phrase", "terms": ["registered", "nurse"], "highlight_body": true },
  "filter": { "tenant_id": 7, "status": "active", "year_min": 2023 },
  "limit": 20
}
```

### Completing words while someone types

`complete` turns what someone has typed so far into whole searches: `attendance pol` into `attendance policy`. Call it on every key press, and search for the one that is picked.

```ts
await products.complete("enamel mu", { limit: 5, filter: { account_id: 7 } }); // ["enamel mug"]
```

- **Everywhere:** `complete(q, { limit, filter })` in TypeScript, Python, PHP and Go, in process and over HTTP, returns a list of texts. `GET` and `POST /indexes/:name/complete` answer `{ "completions": ["attendance policy", ...] }`. In a route of `talonsearch/handler`, add `complete=true` to a search: `/api/search?q=attendance+pol&complete=true`. Your `authorize` applies to it.
- **Which words:** only the last word is completed, from two letters on, and the rest stays as typed. After a space there is nothing to complete. `limit` is 5 when left out, and 20 at most. A word that is typed in full is not in the list. Of the forms of a word, such as `policy` and `policies`, one is shown, because a search for either finds the same.
- **Order:** first the words that most documents have, of those that the filter allows. The words before stay as typed and decide nothing, so a completion can find no document that has all of its words.
- **Filters:** a completion is always a word that stands, in that form, in a document that the filter allows. So nobody is shown a word that only another customer has.
- **Not completed:** a search that starts with `@field`, and a word with `*` or `~` after it.
- **Cost:** in our speed test, 99 of 100 calls in process took less than 0.1 ms on 200,000 documents and less than 2 ms on 10,000,000, also those for the first two letters and those for one customer of many. The first call after opening an index took up to 5 ms on 10,000,000 documents. It takes longer when the files of the index have to come from the disk. Very long documents cost more, because the words are read from their texts: with reports of 70 KB each, 4 ms is usual and 9 ms possible.
- **What it leaves out:** a common word is counted in its first 256 documents, and the rest is estimated from those. In each segment it looks at 65,536 words that start with what was typed, in alphabetical order. Only codes and numbers have more, and one letter more is enough for them.

## PostgreSQL `pgoutput` logical-replication CDC

`talonsearch serve` with a `source` is the simpler way to do this. Use the separate program when replication runs in its own process or needs a pre-created or failover slot.

`talonsearch-pg-cdc` speaks PostgreSQL v3 logical replication (`pgoutput` v1, `SCRAM-SHA-256`, `rustls` TLS) with zero database driver dependencies, per-transaction batching, and `UnchangedToast` preservation.

Prerequisites: `wal_level = logical`, a `REPLICATION` role with `SELECT` on the mapped table(s), `CREATE PUBLICATION <pub> FOR TABLE <schema.table>`, and a primary key unique per target index (integers, or any text type on an index with `"id_type": "string"`; `TRUNCATE` empties the index, unless other tables share it; unparseable `tenant_id`/`year` columns and unrecoverable `UnchangedToast` columns fail loudly).

`--sslmode require` enforces TLS certificate verification via `rustls` (pass `--sslrootcert <ca.pem>` for custom CAs or `--sslmode no-verify` for self-signed dev servers). Worker threads default to `min(vCPUs, 2)` to keep memory low; pass `--threads N` to scale backfill faster. To serve a CDC-owned index over HTTP, run `talonsearchd --read-only-live` or use `openReadOnlyLive` in-process.

Example `mapping.json` (single object or array; leave out every `*_col` to use the `fields` and `stored` of `index_schema` instead; optional per-table `index_dir`, `index_schema`, `backfill_where`, `soft_delete_col`/`soft_delete_value`):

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

```bash
./target/release/talonsearch-pg-cdc \
  --url "$DATABASE_URL" \
  --sslmode require --sslrootcert /etc/ssl/certs/rds-ca.pem \
  --slot talon_slot --publication talon_pub \
  --create-slot --backfill --compact-every 1000 \
  --index-dir ./data --mapping ./mapping.json
```

## MySQL / MariaDB Binlog v4 CDC (`talonsearch-mysql-cdc`)

Like the PostgreSQL program above, this is what `talonsearch serve` does for you, as a separate process with the same `mapping.json`.

`talonsearch-mysql-cdc` streams MySQL 5.7/8.x and MariaDB 10.x/11.x row-based binlogs (`binlog_format = ROW`, `binlog_row_image = FULL`) in pure Rust with `mysql_native_password` + `caching_sha2_password` auth, `rustls` TLS, automatic `INFORMATION_SCHEMA` column and `ENUM` label introspection, consistent-snapshot `--backfill`, per-table `index_dir` isolation, soft-delete rules, bounded reconnect backoff, `min(vCPUs, 2)` default threads, and WAL-synced `binlog.checkpoint` resume (`MYSQL_URL` and `MYSQL_*` env vars supported):

```bash
./target/release/talonsearch-mysql-cdc \
  --url "mysql://cdc_user:secret@127.0.0.1:3306/app?sslmode=prefer" \
  --backfill --compact-every 1000 \
  --index-dir ./data --mapping ./mapping.json
```

## SQLite loadable virtual-table extension (`talonsearch-sqlite`)

`libtalonsearch_sqlite.{so,dylib,dll}` embeds TalonSearch directly inside SQLite (`sqlite3`, Python `sqlite3`, `bun:sqlite`) with zero runtime dependencies. Supports FTS5-style `WHERE <table> MATCH '...'`, `score`, lazy `snippet`, pushed-down Roaring filters (`tenant_id`, `category`, `status`, `year`, `filter` JSON, `sort_by`), `rowid` point lookups, two-phase transactional `INSERT`/`UPDATE`/`DELETE`, relational `JOIN`s, `talonsearch_version()`, and `mode='ro_live'` `state.shm` sync alongside a writer:

It works on any index with integer IDs. An index that maps its own field names is read-only here and shows the engine's names.

```sql
.load ./target/release/libtalonsearch_sqlite
CREATE VIRTUAL TABLE docs USING talonsearch(path='./data/articles', stemmer='english');
INSERT INTO docs(rowid, tenant_id, category, status, year, code, title, body)
  VALUES (1, 7, 'law', 'active', 2026, 'LAW-1', 'Paid Family Leave', 'Employees qualify for paid family leave.');
SELECT rowid, score, title, snippet FROM docs WHERE docs MATCH 'family leave' AND tenant_id = 7 LIMIT 10;
```

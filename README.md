<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.svg?v=2">
    <img alt="talonsearch: Fast full-text search for TypeScript, PHP, Python, Go and SQLite" src="docs/assets/banner-light.svg?v=2" width="100%">
  </picture>
</h1>

<p align="center">
  <a href="https://github.com/bompus/talonsearch/actions/workflows/ci.yml"><img src="https://github.com/bompus/talonsearch/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
  <a href="LICENSE"><img src="https://badgen.net/badge/license/MIT/blue" alt="MIT license"></a>
</p>

<p align="center">
  <a href="#benchmarks">Benchmarks</a>&nbsp;·
  <a href="#quick-start">Quick start</a>&nbsp;·
  <a href="#adding-and-changing-documents">Documents</a>&nbsp;·
  <a href="#languages">Languages</a>&nbsp;·
  <a href="docs/guide.md">Guide</a>&nbsp;·
  <a href="docs/architecture.md">Architecture</a>
</p>

**TalonSearch is a fast full-text search engine for any stack.** Use it from TypeScript and JavaScript (Bun, Node.js, Deno, browsers), PHP, Python, Go, SQLite or Rust, or call it over HTTP from anything else. It gives you ranked keyword search, phrases, typo tolerance, substring matching, highlighted snippets and per-customer filters, in an index smaller than a third of your raw data.

Run it inside your app or as a small server. It can fill itself from PostgreSQL, MySQL or MariaDB and follow their changes. The engine is written in Rust, but you don't need Rust to use it, and the clients have no dependencies.

```ts
import { TalonNativeIndex } from "talonsearch/native"; // Bun or Node.js

using products = TalonNativeIndex.openOrCreate("./products", {
  schema: {
    fields: { title: "name", body: "description", tenant_id: "account_id" },
    stored: ["price"],
  },
});

products.upsert([
  { id: 1, name: "Enamel mug", description: "For camping", account_id: 7, price: 12.5 },
]);
products.update(1, { price: 9 }); // changes only the price

products.search("mugs", { filter: { account_id: 7 }, include_docs: true });
// finds "Enamel mug": "mugs" matches "mug"
```

**Good fit:** searching articles, tickets, products, handbooks or records in an app with many customers. Tested from 200,000 to 10,000,000 documents on one machine.

**Not a fit:** clusters of machines, vector or semantic search, or splitting Chinese, Japanese and Korean text into words.

## Benchmarks

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/scorecard-dark.svg?v=1">
  <img alt="Four bar charts comparing 12 search engines on the same 200,000 documents: index size on disk, server memory, build time and common-word search latency. TalonSearch is first in all four, with a 33 MB index, 33 MB of memory, a 0.24 second build and a 0.01 ms search." src="docs/scorecard-light.svg?v=1" width="100%">
</picture>

TalonSearch is fastest on 9 of the 10 query types tested, and about 22 times as fast as the next engine on a common word. SQLite FTS5 wins substring search, at 0.003 ms against 0.008 ms, both in process.

At **10,000,000 documents** (6 GB of JSON) TalonSearch builds in **13.7 s**, takes **1.66 GiB** on disk, runs in **162.8 MB** of memory, and answers a common word in 0.05 ms.

<details>
<summary><b>What each engine can do</b></summary>

TalonSearch first, then alphabetical.

<!-- engines:start -->

| Engine                  | License       | Query types | Gaps                                                    | Finds a new document in |
| ----------------------- | ------------- | :---------: | ------------------------------------------------------- | ----------------------: |
| **TalonSearch**         | **MIT**       |  **10/10**  | **None**                                                |             **0.03 ms** |
| Apache Solr             | Apache-2.0    |    10/10    | None                                                    |                 6.99 ms |
| Elasticsearch           | ELv2/AGPL     |    10/10    | None                                                    |                 7.56 ms |
| Manticore Search RT     | GPLv3         |    9/10     | Typo matching needs its Buddy helper                    |                 0.39 ms |
| Meilisearch             | MIT           |    9/10     | No substring search                                     |                34.30 ms |
| ParadeDB pg_search      | AGPL-3.0      |    10/10    | Ties can change order between runs                      |                 0.89 ms |
| PGroonga                | PG/LGPL       |    9/10     | No typo matching                                        |                 3.55 ms |
| PostgreSQL 19 Core      | PostgreSQL    |    10/10    | Slow typo matching; ties can change order between runs  |                 0.27 ms |
| Sphinx Search           | Prop./GPL     |    9/10     | No typo matching; live updates need a second index type |                 0.17 ms |
| SQLite FTS5             | Public Domain |    9/10     | No typo matching; filters run after the search          |                 0.19 ms |
| TigerData pg_textsearch | PostgreSQL    |    9/10     | No phrases; slow typo matching                          |                 0.30 ms |
| Typesense               | GPLv3         |    9/10     | No phrases with word forms                              |                 1.32 ms |

<!-- engines:end -->

</details>

[docs/benchmarks.md](docs/benchmarks.md) has every query for every engine, the versions and settings used, and how to repeat the runs.

## Quick start

Releases come with prebuilt packages and programs, so you won't need Rust. The first release is not out yet; until then, [build from source](#build-from-source).

### Inside your app

The example at the top is TypeScript. The other languages work the same way:

```python
from talonsearch import TalonNativeIndex

with TalonNativeIndex.open_or_create("./products") as index:
    index.upsert({"id": 1, "title": "Enamel mug", "body": "For camping"})
    index.search("mugs", include_docs=True)
```

```php
$index = TalonSearch\TalonNativeIndex::openOrCreate('./products');
$index->upsert(['id' => 1, 'title' => 'Enamel mug', 'body' => 'For camping']);
$index->search('mugs', ['include_docs' => true]);
```

```go
index, err := talonsearch.OpenOrCreateNative("./products", nil)
index.Upsert(talonsearch.Doc{ID: 1, Title: "Enamel mug", Body: "For camping"})
index.Search("mugs", &talonsearch.SearchOptions{IncludeDocs: true})
```

```sql
CREATE VIRTUAL TABLE products USING talonsearch(path='./products'); -- in SQLite
```

### As a server, filled from your database

Describe your indexes in `talonsearch.json`. `talonsearch init` drafts one from your database when `DATABASE_URL` is set.

```json
{
  "indexes": {
    "products": {
      "fields": { "title": "name", "body": ["summary", "description"], "tenant_id": "account_id" },
      "stored": ["price"],
      "source": { "url": "$DATABASE_URL", "table": "products", "soft_delete": "deleted_at" }
    }
  }
}
```

```bash
talonsearch check   # show sample rows as they would be indexed; writes nothing
talonsearch serve   # fill the index, follow changes, answer searches on 127.0.0.1:7700
```

Search it from any language, or with a plain HTTP request:

```ts
import { TalonHttpClient } from "talonsearch";

const products = new TalonHttpClient().index("products");
await products.search("enamel mug", { filter: { account_id: 7 }, include_docs: true });
```

```bash
curl "http://127.0.0.1:7700/indexes/products/search?q=enamel+mug&account_id=7"
```

No database? Leave out `source`, then load a file with `talonsearch import products products.csv`, or write from your app as below.

### Build from source

Needs Rust 1.89 or later. The programs and libraries land in `target/release`:

```bash
cargo build --release --workspace
```

## Adding and changing documents

The same calls work in every language, over HTTP and in process:

| Call                  | What it does                                                             |
| --------------------- | ------------------------------------------------------------------------ |
| `upsert(docs)`        | Add or replace: one document or many                                     |
| `update(id, changes)` | Change only the fields you pass                                          |
| `delete(ids)`         | Remove one or many                                                       |
| `sync(docs)`          | Make the index match exactly: write what changed, delete what is missing |

`sync` skips unchanged documents, deletes nothing until every document has arrived, and refuses an empty list unless you allow it. A rejected document names itself: ``document 37 (id 912): unknown field `titel`; did you mean `title`?``

### Your fields

Every index has three searched fields (`title`, `code`, `body`), four filters (`tenant_id`, `category`, `status`, `year`) and an `id`. `fields` maps yours onto them, and searches, filters and results then use your names.

| Setting          | Example                                          | Effect                                                      |
| ---------------- | ------------------------------------------------ | ----------------------------------------------------------- |
| `fields`         | `{ "title": "name", "body": ["intro", "text"] }` | Map your names. `title`, `code` and `body` can join several |
| `stored`         | `["price", "url"]`                               | Keep extra fields and return them with results              |
| `id_type`        | `"string"`                                       | Use UUIDs or other text IDs instead of integers             |
| `unknown_fields` | `"ignore"` or `"store"`                          | Accept fields you did not map (the default is an error)     |

Matches in `title` count most, then `code`, then `body`. [The guide](docs/guide.md) covers every setting.

## Ways to run it

| Mode                       | Best for                                       | How                                                                  |
| -------------------------- | ---------------------------------------------- | -------------------------------------------------------------------- |
| **In your process**        | One app, a command-line tool, a desktop app    | `TalonNativeIndex` in TypeScript, Python or PHP; `NativeIndex` in Go |
| **HTTP server**            | Several services or languages                  | `talonsearch serve`, over TCP or a Unix socket                       |
| **Filled from a database** | Data that already lives in PostgreSQL or MySQL | A `source` in the config: follow a table, or re-run a query          |
| **Live reader**            | Many app processes reading beside one writer   | `openReadOnlyLive`: sees new writes with no network call             |
| **Inside SQLite**          | Apps already on SQLite                         | `CREATE VIRTUAL TABLE docs USING talonsearch(path='./docs')`         |

## Languages

| Language            | Package & docs                                         | Transports                                                    |
| ------------------- | ------------------------------------------------------ | ------------------------------------------------------------- |
| **TypeScript / JS** | [packages/talonsearch](packages/talonsearch/README.md) | `fetch` HTTP/UDS, Fetch & Node handlers, Bun FFI, Node-API    |
| **Python**          | [packages/python](packages/python/README.md)           | stdlib HTTP/UDS + `ctypes` native FFI (`open_read_only_live`) |
| **PHP**             | [packages/php](packages/php/README.md)                 | `ext-curl` HTTP/UDS + `ext-ffi` native (`openReadOnlyLive`)   |
| **Go**              | [packages/go](packages/go/README.md)                   | pure-Go `net/http` TCP/UDS + runtime-loaded `NativeIndex`     |

## Search features

- **Ranked multi-field search:** BM25F scoring with index-time and query-time `field_weights`, `3×` title-weighted proximity, and `2.5×` title-phrase boosts.
- **Query operators:** default OR with proximity, explicit `AND`, exclusion (`-term` / `NOT`), field scopes (`@title`, `@code`, `@body`, `@(title,code)`), and match-all (`""` / `*`).
- **Phrases, prefixes, substrings, and typos:** exact and slop phrases (`"a b"~3`), prefix (`pol*`), single and multi-term infix (`*sub*`, `*a*|*b*`, `*a* *b*`), and edit-distance 1–2 fuzzy (`term~1`).
- **18 stemmer languages + synonyms:** Snowball stemmers for European, Arabic, Tamil, and Turkish languages, plus `"none"` for exact SKU/admin matching and query-time synonyms.
- **Fast filters, facets, and sorting:** `tenant_id` / `tenant_ids`, `status` / `statuses` / `exclude_statuses`, `category` / `categories` / `exclude_categories`, `year_min` / `year_max`, facet counts, and `relevance` / `year_*` / `id_*` sorting.
- **Snippets, hydration, and explanations:** multi-term cluster snippets (`highlight_body: true`), one-round-trip `include_docs: true`, pagination (`offset`, `need_exact_total`), and `explain: true` score breakdowns.
- **Live durability:** single-writer `writer.lock`, WAL updates with auto-flush, tiered compaction, and zero-IPC shared-memory live reads.

## Security

`talonsearchd` has no built-in authentication and binds `127.0.0.1:7700` by default. Keep it on loopback or a local Unix socket, or front it with `talonsearch/handler` (using `authorize` to enforce per-tenant ACLs) or an authenticated reverse proxy. See [SECURITY.md](SECURITY.md) for reporting vulnerabilities.

## Development

```bash
bun install --frozen-lockfile
bun run check        # Rust fmt/clippy/tests, oxlint, typecheck, shellcheck, benchmark docs, conformance
bun run test:node    # Node-API ESM test
bun run test:sqlite  # SQLite loadable extension tests
bun run bench:full   # Reproducible 200,000-doc benchmark
```

See [CONTRIBUTING.md](CONTRIBUTING.md) and [docs/architecture.md](docs/architecture.md) for workspace layout and storage internals.

## Sponsoring

If TalonSearch is useful to you, consider sponsoring its development:

- [GitHub Sponsors](https://github.com/sponsors/bompus)
- [Ko-fi](https://ko-fi.com/bompus)

## License

MIT — see [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.svg?v=3">
    <img alt="TalonSearch: Fast full-text search for TypeScript, PHP, Python, Go and SQLite" src="docs/assets/banner-light.svg?v=3" width="100%">
  </picture>
</h1>

<p align="center">
  <a href="https://github.com/bompus/talonsearch/actions/workflows/ci.yml"><img src="https://github.com/bompus/talonsearch/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
  <a href="LICENSE"><img src="https://badgen.net/badge/license/MIT/blue" alt="MIT license"></a>
</p>

<p align="center">
  <a href="#quick-start">Quick start</a>&nbsp;·
  <a href="#adding-and-changing-documents">Load your data</a>&nbsp;·
  <a href="#languages">Pick a language</a>&nbsp;·
  <a href="#benchmarks">Compare speed</a>&nbsp;·
  <a href="docs/guide.md">Read the guide</a>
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

**Good fit**

- Searching articles, tickets, products, handbooks or records, from a few up to 10,000,000 documents on one machine.
- Apps with many customers, where each may see only their own documents.
- Data in PostgreSQL, MySQL or MariaDB that should be searchable moments after it changes.

**Not a fit**

- One index split across several machines, or automatic failover for data your app writes straight to TalonSearch. Elasticsearch and Typesense do that. (Fed from a database, [each server keeps its own copy](docs/guide.md#several-search-servers).)
- Vector or semantic search.
- Chinese, Japanese or Korean text, which it does not split into words.

## Benchmarks

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/scorecard-dark.svg?v=2">
  <img alt="Four bar charts comparing 12 search engines on the same 200,000 documents: index size on disk, server memory, build time and common-word search latency. TalonSearch is first in all four, with a 33 MiB index, 33 MiB of memory, a 0.24 second build and a 0.008 ms search." src="docs/scorecard-light.svg?v=2" width="100%">
</picture>

At 200,000 documents, TalonSearch in process is fastest on all 10 query types tested. As a server it is about 22 times as fast as the next engine on a common word. The closest is substring search, where SQLite FTS5 takes 0.0033 ms to return any 20 matches and TalonSearch takes 0.0029 ms to rank and count them all.

At **10,000,000 documents** (5.9 GiB of JSON) TalonSearch builds in **12.2 s** and takes **1.66 GiB** on disk. A common word takes 0.069 ms in process, or 0.077 ms as a server, which runs in **252.7 MiB** of memory.

In a separate run [against the other 11 engines at that size](docs/benchmarks.md#all-12-engines-at-1-and-10-million-documents), it is fastest on 9 of the 10 query types. SQLite FTS5 is faster at substring search, where it returns any 20 matches, unranked. Meilisearch uses less memory: 299 MiB against 589 MiB, read there after more kinds of search.

The chart shows TalonSearch as a server, measured on 2026-12-21. [The benchmarks page](docs/benchmarks.md) has every query for every engine, [what each engine can do](docs/benchmarks.md#what-each-engine-can-do), the versions and settings used, and how to repeat the runs.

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

Needs Rust 1.100 or later. The in-process library alone needs 1.90. The programs and libraries land in `target/release`:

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

Every index has three searched fields (`title`, `code`, `body`), four filters (`tenant_id`, `category`, `status`, `year`) and an `id`. The `fields` setting maps yours onto them, and searches, filters and results then use your names. `stored` keeps extra fields to return with results, and `"id_type": "string"` accepts UUIDs. [The guide](docs/guide.md#your-fields) covers every setting.

## Ways to run it

| Mode                       | Best for                                       | How                                                          |
| -------------------------- | ---------------------------------------------- | ------------------------------------------------------------ |
| **In your process**        | One app, a command-line tool, a desktop app    | `TalonNativeIndex` in TypeScript, Python, PHP or Go          |
| **HTTP server**            | Several services or languages                  | `talonsearch serve`, over TCP or a Unix socket               |
| **Filled from a database** | Data that already lives in PostgreSQL or MySQL | A `source` in the config: follow a table, or re-run a query  |
| **Live reader**            | Many app processes reading beside one writer   | `openReadOnlyLive`: sees new writes with no network call     |
| **Inside SQLite**          | Apps already on SQLite                         | `CREATE VIRTUAL TABLE docs USING talonsearch(path='./docs')` |

## Languages

| Language            | Package & docs                                         | Transports                                                     |
| ------------------- | ------------------------------------------------------ | -------------------------------------------------------------- |
| **TypeScript / JS** | [packages/talonsearch](packages/talonsearch/README.md) | `fetch` HTTP/UDS, Fetch & Node handlers, Bun FFI, Node-API     |
| **Python**          | [packages/python](packages/python/README.md)           | stdlib HTTP/UDS + `ctypes` native FFI (`open_read_only_live`)  |
| **PHP**             | [packages/php](packages/php/README.md)                 | `ext-curl` HTTP/UDS + `ext-ffi` native (`openReadOnlyLive`)    |
| **Go**              | [packages/go](packages/go/README.md)                   | pure-Go `net/http` TCP/UDS + runtime-loaded `TalonNativeIndex` |

## Search features

- Ranking that weighs title, code and body, and favors words that appear close together
- `AND`, exclusions, exact and loose phrases, prefixes, substrings and typo matching
- Word forms in 18 languages, and synonyms
- Filters, facet counts and sorting
- Highlighted snippets and score explanations

[The guide](docs/guide.md#search-features) has the details and the [query syntax](docs/guide.md#query-syntax--structured-json).

## Security

`talonsearchd` has no built-in authentication and binds `127.0.0.1:7700` by default. Keep it on loopback or a local Unix socket, or front it with `talonsearch/handler` (using `authorize` to enforce per-tenant ACLs) or an authenticated reverse proxy. See [SECURITY.md](SECURITY.md) for reporting vulnerabilities.

## Development

[CONTRIBUTING.md](CONTRIBUTING.md) has the build, test and check commands. [docs/architecture.md](docs/architecture.md) explains the code layout and storage format.

## Sponsoring

If TalonSearch is useful to you, consider sponsoring its development:

- [GitHub Sponsors](https://github.com/sponsors/bompus)
- [Ko-fi](https://ko-fi.com/bompus)

## License

MIT — see [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

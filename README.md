<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.svg?v=4">
    <img alt="TalonSearch: Fast full-text search, inside your app or as a server" src="docs/assets/banner-light.svg?v=4" width="100%">
  </picture>
</h1>

<p align="center">
  <a href="https://github.com/bompus/talonsearch/actions/workflows/ci.yml"><img src="https://github.com/bompus/talonsearch/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
  <a href="LICENSE"><img src="https://badgen.net/badge/license/MIT/blue" alt="MIT license"></a>
</p>

<p align="center">
  <a href="https://docs.bompus.com/talonsearch/">Documentation</a>&nbsp;·
  <a href="#quick-start">Quick start</a>&nbsp;·
  <a href="docs/benchmarks.md"><strong>Benchmarks</strong></a>&nbsp;·
  <a href="docs/comparison.md"><strong>Feature comparison</strong></a>&nbsp;·
  <a href="#languages">Languages</a>&nbsp;·
  <a href="docs/first-search.md">First search</a>
</p>

**TalonSearch is a fast full-text search engine for any stack.** Use it from TypeScript and JavaScript (Bun, Node.js, Deno, browsers), PHP, Python, Go, Kotlin on Android, SQLite or Rust, or call it over HTTP from anything else. It gives you ranked keyword search, phrases, typo tolerance, substring matching, highlighted snippets and per-customer filters, in an index smaller than a third of your raw data.

Run it inside your app, as a small server, or [in the browser](docs/browser.md) without one. It can fill itself from PostgreSQL, MySQL or MariaDB and follow their changes. The engine is written in Rust, but you don't need Rust to use it, and the clients have no dependencies.

```ts
import { TalonNativeIndex } from "talonsearch/native"; // Bun or Node.js 24; compile it first for Node.js 22

using products = TalonNativeIndex.openOrCreate("./products", {
  schema: {
    // Every field of your documents, and what it is.
    fields: { name: "title", description: "text", price: "number", account_id: "customer" },
  },
});

products.upsert([
  { id: 1, name: "Enamel mug", description: "For camping", account_id: 7, price: 12.5 },
]);
products.update(1, { price: 9 }); // changes only the price

const found = products.search("mugs", {
  filter: { account_id: 7, price: { max: 20 } },
  include_docs: true,
});
console.log(found.hits[0]?.doc?.name); // Enamel mug
```

**Good fit**

- Searching articles, tickets, products, handbooks or records, from a few up to 10,000,000 documents on one machine.
- Apps with many customers, where each may see only their own documents.
- Data in PostgreSQL, MySQL or MariaDB that should be searchable moments after it changes.

**Not a fit**

- One index split across several machines, or automatic failover for data your app writes straight to TalonSearch. Elasticsearch and Typesense do that. (Fed from a database, [each server keeps its own copy](docs/several-servers.md).)
- Vector or semantic search.
- Chinese, Japanese or Korean word splitting. CJK runs are matched as overlapping character bigrams instead, so sub-terms of a compound are found.

> **Compare TalonSearch across 12 search engines:**
> [12-Engine Benchmarks (1M & 10M docs)](docs/benchmarks.md) · [12-Engine Feature Comparison](docs/comparison.md) · [Full Documentation on docs.bompus.com](https://docs.bompus.com/talonsearch/)

## Benchmarks

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/scorecard-dark.svg?v=10">
  <img alt="Four bar charts comparing 12 search engines on the same 1,000,000 documents: index size on disk, server memory, build time and common-word search time. TalonSearch is first in all four, with a 175 MiB index, 17 MiB of memory, a 0.87 second build and a 0.011 ms search." src="docs/scorecard-light.svg?v=10" width="100%">
</picture>

At **1,000,000 documents** (607 MiB of JSON), TalonSearch is the fastest of 12 engines on 9 of the 10 kinds of search. On a common word the server is 25 times as fast as the next engine. Part of a word is the one it loses: SQLite FTS5 returns any 20 matches in 0.003 ms. TalonSearch ranks all of them first and takes 0.020 ms; SQLite needs 1.16 ms to rank and count them.

At **10,000,000 documents** (5.9 GiB of JSON) it is still first on 9 of 10, and first in build time, index size and memory. The server builds in **8.4 s**, takes **1.72 GiB** on disk and **89 MiB** of memory, and answers a common word in 0.024 ms. Meilisearch, next in memory, uses 11.9 times as much.

The chart shows TalonSearch as a server, measured on 2026-12-22 to 2026-12-29.

> **[Read the full 12-engine benchmarks](docs/benchmarks.md)** — 1M and 10M charts, 200K–10M scaling, every query for every engine, and methodology.
>
> **[See the 12-engine feature comparison](docs/comparison.md)** — where each engine runs, search and ranking capabilities, database sync, clustering, and when to pick something else.

## Quick start

Install a prebuilt package (`npm install talonsearch`, `pip install talonsearch`, `docker pull ghcr.io/bompus/talonsearch`), or grab the server binaries, shared libraries, and Android `.aar` from [GitHub Releases](https://github.com/bompus/talonsearch/releases). [Install](docs/install.md) has the commands for every language and platform.

### Inside your app

The example at the top is TypeScript. The other languages do the same with the same index:

```python
from talonsearch import TalonNativeIndex

schema = {
    "fields": {"name": "title", "description": "text", "price": "number", "account_id": "customer"},
}
mug = {"id": 1, "name": "Enamel mug", "description": "For camping", "account_id": 7, "price": 9}

with TalonNativeIndex.open_or_create("./products", schema=schema) as products:
    products.upsert(mug)
    found = products.search("mugs", filter={"account_id": 7}, include_docs=True)
    print(found["hits"][0]["doc"]["name"])  # Enamel mug
```

```php
$products = TalonSearch\TalonNativeIndex::openOrCreate('./products', [
    'fields' => ['name' => 'title', 'description' => 'text', 'price' => 'number', 'account_id' => 'customer'],
]);
$products->upsert(['id' => 1, 'name' => 'Enamel mug', 'description' => 'For camping', 'account_id' => 7, 'price' => 9]);
$found = $products->search('mugs', ['filter' => ['account_id' => 7], 'include_docs' => true]);
```

```go
products, err := talonsearch.OpenOrCreateNative("./products", &talonsearch.NativeOptions{Schema: &talonsearch.Schema{
	Fields: talonsearch.Fields{
		{Name: "name", Is: "title"}, {Name: "description", Is: "text"},
		{Name: "price", Is: "number"}, {Name: "account_id", Is: "customer"},
	},
}})
if err != nil {
	log.Fatal(err)
}
defer products.Close()
mug := map[string]any{"id": 1, "name": "Enamel mug", "description": "For camping", "account_id": 7, "price": 9}
if _, err := products.Upsert(mug); err != nil {
	log.Fatal(err)
}
found, err := products.Search("mugs", &talonsearch.SearchOptions{
	Filter:      talonsearch.Filter{"account_id": 7},
	IncludeDocs: true,
})
if err != nil {
	log.Fatal(err)
}
fmt.Println(len(found.Hits)) // 1
```

```sql
CREATE VIRTUAL TABLE products USING talonsearch(path='./products'); -- in SQLite
```

### As a server, filled from your database

Describe your indexes in `talonsearch.json`. `talonsearch init` drafts one from your database when `DATABASE_URL` is set.

```json talonsearch.json
{
  "indexes": {
    "products": {
      "fields": {
        "name": "title",
        "summary": "text",
        "description": "text",
        "price": "number",
        "account_id": "customer"
      },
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

const client = new TalonHttpClient({ baseUrl: "http://127.0.0.1:7700" });
const products = client.index("products");
const found = await products.search("enamel mug", { filter: { account_id: 7 } });
console.log(found.hits.length); // 1
```

```bash
curl "http://127.0.0.1:7700/indexes/products/search?q=enamel+mug&account_id=7"
```

No database? Leave out `source`, then load a file with `talonsearch import products products.csv`, or write from your app as below.

### Build from source

Needs Rust 1.100 or later. The programs and libraries land in `target/release`, and [Install](docs/install.md) says how each language finds them:

```bash
cargo build --release --workspace
```

Then [make a first search](docs/first-search.md), step by step. If something fails, see [Troubleshooting](docs/troubleshooting.md).

If TalonSearch is useful to you, please [star it on GitHub](https://github.com/bompus/talonsearch). It helps other
people find it.

## Adding and changing documents

The same calls work in every language, over HTTP and in process ([how each language writes them](docs/documents.md#the-calls-in-each-language)):

| Call                  | What it does                                                             |
| --------------------- | ------------------------------------------------------------------------ |
| `upsert(docs)`        | Add or replace: one document or many                                     |
| `update(id, changes)` | Change only the fields you pass                                          |
| `delete(ids)`         | Remove one or many                                                       |
| `sync(docs)`          | Make the index match exactly: write what changed, delete what is missing |

`sync` skips unchanged documents, deletes nothing until every document has arrived, and refuses an empty list unless you allow it. A rejected document names itself: ``document 37 (id 912): unknown field `titel`; did you mean `title`?``

### Your fields

One list says what each field of your documents is: a `title`, `heading`, `code`, `text` or `html` to search, a `filter`, `number` or `date` to filter, count and sort by, the `customer` it belongs to, or something to `keep` and show. `text_id` is for IDs that are texts, such as UUIDs. Searches, filters and results use your names. [Your fields](docs/fields.md) has the whole list.

## Ways to run it

| Mode                       | Best for                                       | How                                                          |
| -------------------------- | ---------------------------------------------- | ------------------------------------------------------------ |
| **In your process**        | One app, a command-line tool, a desktop app    | `TalonNativeIndex` in TypeScript, Python, PHP or Go          |
| **On a phone**             | Android apps that search without a network     | `TalonNativeIndex` in Kotlin                                 |
| **HTTP server**            | Several services or languages                  | `talonsearch serve`, over TCP or a Unix socket               |
| **Filled from a database** | Data that already lives in PostgreSQL or MySQL | A `source` in the config: follow a table, or read a view     |
| **Live reader**            | Many app processes reading beside one writer   | `openReadOnlyLive`: sees new writes with no network call     |
| **Inside SQLite**          | Apps already on SQLite                         | `CREATE VIRTUAL TABLE docs USING talonsearch(path='./docs')` |

## Languages

| Language              | Package & docs                                         | Transports                                                                                                |
| --------------------- | ------------------------------------------------------ | --------------------------------------------------------------------------------------------------------- |
| **TypeScript / JS**   | [packages/talonsearch](packages/talonsearch/README.md) | `fetch` HTTP/UDS, Fetch & Node handlers, Bun FFI, Node-API, [WebAssembly in the browser](docs/browser.md) |
| **Python**            | [packages/python](packages/python/README.md)           | stdlib HTTP/UDS + `ctypes` native FFI (`open_read_only_live`)                                             |
| **PHP**               | [packages/php](packages/php/README.md)                 | `ext-curl` HTTP/UDS + `ext-ffi` native (`openReadOnlyLive`)                                               |
| **Go**                | [packages/go](packages/go/README.md)                   | pure-Go `net/http` TCP/UDS + runtime-loaded `TalonNativeIndex`                                            |
| **Kotlin on Android** | [packages/android](packages/android/README.md)         | in the app, for ARM64 and x86-64 from Android 7.0                                                         |

**Supported platforms:** the libraries and programs run on Linux (x86-64 and ARM, glibc 2.34 or later), macOS (Intel and Apple silicon), Windows (x86-64) and Android (ARM64 and x86-64 from Android 7.0). The engine in a web page is tested in Chromium, Firefox and WebKit, which Safari is built on.

## Search features

- Ranking that counts a match in a title or a product code for more, and favors words that appear close together
- `AND`, exclusions, exact and loose phrases, prefixes, substrings, typo matching, typing mistakes (`allow_typos`), and "Did you mean"
- Word forms in 28 languages, and synonyms
- Filters, counts and sorting by any of your fields: texts, numbers, dates, yes/no values, and lists of them
- Grouped results (`group_by`), disjunctive `any`/`all` filter branches, and filtering by document ID
- Chinese, Japanese and Korean text matched as overlapping character bigrams
- Highlighted titles and snippets, and score explanations

[Searching](docs/searching.md) has the details and the [query syntax](docs/searching.md#query-syntax).

## Documentation

Read it on [docs.bompus.com](https://docs.bompus.com/talonsearch/), with search, or here: the [overview](docs/README.md) lists every page: filling an index, searching, running the server, backups, [benchmarks](docs/benchmarks.md), and [feature comparison](docs/comparison.md).

## Security

`talonsearchd` has no built-in authentication and binds `127.0.0.1:7700` by default. In the Docker image it listens on every address of the container, so other containers on its network can reach it, and with `--network host` the machine's network can too: [who can reach it](docs/install.md#the-server-in-docker). Keep it on loopback or a local Unix socket, or front it with `talonsearch/handler` (using `authorize` to enforce per-tenant ACLs) or an authenticated reverse proxy. See [SECURITY.md](SECURITY.md) for reporting vulnerabilities.

## Development

[CONTRIBUTING.md](CONTRIBUTING.md) has the build, test and check commands. [docs/architecture.md](docs/architecture.md) explains the code layout and storage format.

## Sponsoring

If TalonSearch is useful to you, consider sponsoring its development:

- [GitHub Sponsors](https://github.com/sponsors/bompus)
- [Ko-fi](https://ko-fi.com/bompus)

## License

MIT — see [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

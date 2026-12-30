# Changelog

What changed for users between releases of TalonSearch.

## Unreleased

### Added

- **Disjunctive (`any` / `all`) filter clauses:** filters now support `"any": [FilterA, FilterB]` (OR across branches) and `"all": [FilterA, FilterB]` (AND across nested groups) alongside top-level fields, evaluated via Roaring bitmap union inside a single search and validated recursively in `talonsearch/handler`.
- **Zero-IPC `state.shm` writer health and staleness metadata:** bytes `[24..64]` of the 64-byte `state.shm` header now carry seqlock-protected `writer_state` (`unknown` / `ready` / `filling` / `stale`), `heartbeat_ms`, `last_sync_ms`, `source_lsn` (serialized as a lossless decimal string in JSON), and `health_seq` slots (`TalonEngine::set_writer_health` / `update_writer_health` / `writer_health`, surfaced as optional `writer_health` in `stats` JSON across TypeScript, Python, PHP, Go, and `GET /indexes/:name/stats`, omitted when unset). `talonsearch serve` (including headless `"http": "none"`) and its PostgreSQL/MySQL CDC and timer sync loops publish live fill, ready, heartbeat, cursor, and stale transitions directly into `state.shm`.
- **`heading` searchable field tier:** schema fields marked `"heading"` (or `"heading html"`) add a fourth BM25F ranking tier between `title` and `code` (`title` 3.0 > `heading` 2.75 > `code` 2.5 > `text` 1.0) using the fourth 2-bit position slot and a dedicated field-presence bit in postings, with full `@heading` / `@<field>` query scoping, per-query and schema `weights`, highlighting, `explain` (`tf_heading`), `searchIds`, `complete`, `export`, and automatic `talonsearch upgrade` from earlier index formats.
- **`highlight_escape_html: true`:** opt-in HTML escaping of `&`, `<`, `>`, `"`, and `'` in document text inside `snippet` and `highlighted_title` while leaving `highlight_pre`/`highlight_post` (default `<mark>`/`</mark>`) and `...` untouched and keeping `snippet_chars` measured on unescaped source characters (supported across `talonsearch-core`, `talonsearchd` GET/POST, `talonsearch/handler`, TypeScript, Python, PHP, and Go; default `false`).
- **Heterogeneous multi-index `POST /msearch`:** top-level `POST /msearch` batches up to 128 independent searches across indexes with different schemas, languages, ID types, filters, and `include_private` settings in one HTTP round-trip (`{ "requests": [...] }` or bare JSON array where each item names its own `"index"`), exposed as `msearchIndexes` (TypeScript, PHP), `msearch_indexes` (Python), and `MSearchIndexes` (Go) on `TalonHttpClient`.
- **Mixed-length tokens in `infix_terms`:** needles in `infix_terms` queries that are 1 UTF-8 byte after case and accent folding (such as `"a"` in `["a", "queen"]`, `"i"` and `"9"` in `["i", "9"]`, or `"é"` folding to `"e"`) fall back to exact-stem word matching instead of forcing zero hits, while needles of two or more UTF-8 bytes after folding (including multibyte characters like `"中"`) continue to expand through the infix dictionary across single-index search, `searchIds`, `SeveralIndexes`, `combined` queries, highlighting, and `no_hits` explanations.
- **Schema-enforced `require_customer_filter`:** indexes with a `customer` field can set `"require_customer_filter": true` in their schema to require a customer filter on every search, `searchIds`, and `complete` operation (including `msearch`, multi-index searches, and SQLite/FFI/WASM reads) and reject requests that omit it while still allowing full-index syncs. Direct stored-document reads by ID (`getDoc` / `getDocs`, `GET /indexes/:name/documents/:id`, `POST /indexes/:name/documents/get`) remain unscoped and require application-level customer authorization.
- **`default_operator: "and"`:** text searches (`search`, `searchIds`, `searchIndexes`, HTTP `GET`/`POST`, `talonsearch/handler`) accept `default_operator: "and"` (default `"or"`) to require every space-separated or punctuation-split word unless separated by `OR` / `|`.
- **`prefix_last_term: true`:** opt-in search-as-you-type prefix matching on a trailing plain word (`>= 2` letters, no trailing space) across text searches (`search`, `searchIds`, `searchIndexes`, HTTP `GET`/`POST`, `talonsearch/handler`, and all clients), keeping exact/stemmed matches (and synonyms) ranked ahead of prefix-only matches without triggering `allow_typos` or `suggest_spelling` while the partial tail matches a dictionary prefix, and automatically falling back to `allow_typos` / `suggest_spelling` when the trailing prefix matches zero dictionary words.
- **Role-scoped `private` text fields:** schema fields marked `"private"` or `"private html"` live in an isolated companion view excluded from default search, BM25 rarity, `allow_typos`, `did_you_mean`, `complete`, `no_hits`, and public `include_docs` unless the caller opts in with `include_private: true` (and in `talonsearch/handler`, only server-side `authorize()` can enable `include_private: true`).
- **Hybrid `every` + HTTP document writes (`allow_writes: true`):** polled `source` configs (`every`, or `query` without `follow`) accept `"allow_writes": true` so applications can push real-time `POST`/`PATCH`/`DELETE /documents` updates while `talonsearch serve` reconciles against the database on its timer (preserving concurrent HTTP writes across in-progress syncs while keeping `/sync` and index deletion config-owned).
- **Possessive `'s` / `’s` stripping:** trailing possessive `'s` and `’s` are stripped across tokenization, phrase matching, and highlighting so `children's shoes` and `children shoes` match each other without emitting a stray `s` token. Existing indexes upgrade cleanly via `talonsearch upgrade` or automatic startup upgrade.
- **Browser loader ergonomics and query `AbortSignal`:** `TalonBrowserIndex.openOrCreate` and `createEmpty` accept `wasmUrl`, `workerUrl`, `wasmModule` (pre-compiled `WebAssembly.Module`), and `worker: false` (main-thread mode for `createEmpty`; refused on `openOrCreate` because IndexedDB persistence runs in a web worker), and browser queries (`search`, `searchStructured`, `msearch`, `searchIds`, `complete`) accept `signal?: AbortSignal` to reject aborted calls immediately without stopping the worker.
- **OpenAPI 3.1.0 specification (`docs/openapi.yaml`):** machine-readable schema for every `talonsearchd` HTTP route, query parameter, request/response payload (including packed binary `/ids`), and error response.

### Changed

- **Smaller browser WebAssembly downloads:** `talonsearch/browser` now ships a slim English/`none` build (`talonsearch-en.wasm`, 451 KiB Brotli-11 / 583 KiB gzip / 1.48 MiB raw, down 54.1% from 982 KiB Brotli-11) alongside the full 28-language build (`talonsearch.wasm`, 531 KiB Brotli-11 / 692 KiB gzip / 1.95 MiB raw, down 45.9%), automatically choosing the smaller build for English and `none` indexes and falling back to `talonsearch.wasm` if only that file is hosted. Local WASM builds no longer require `clang`.

### Fixed

- **MariaDB Galera binlog following & `talonsearch check` diagnostics:** MariaDB Galera nodes with `log_bin = ON` and `wsrep_on = ON` are no longer falsely refused when `log_slave_updates = OFF` (MariaDB's wsrep applier unconditionally enables binlogging for Galera writesets; async replicas and MySQL/Percona Galera still require `log_slave_updates = ON`), and `talonsearch check` now runs server-setting and replication-grant checks for live `table` sources up front just as it does for `follow`.
- **SQLite extension on SQLite `< 3.46.0`:** disable `LIMIT`/`OFFSET` pushdown before SQLite 3.46.0 so queries combining `MATCH` with same-table column comparisons (such as `WHERE docs MATCH 'mug' AND price >= in_stock LIMIT 7`) no longer drop matching rows on older system SQLite builds (including Ubuntu 24.04's SQLite 3.45.1).

## 0.1.1 - 2026-12-29

First published release (supersedes `v0.1.0`, whose release workflow failed in CI before publishing).

### Fixed

- Allow `clippy::manual_is_multiple_of` at the workspace level so CI lint checks stay consistent across Rust 1.90+ toolchains.
- Handle zero-length and missing repairable segment files without calling `Mmap` on empty mappings, fixing `InvalidInput` errors on Windows.

### Added

- **Search:** words in all their forms, exact phrases, parts of words, prefixes, typos, excluded words, one field only, and any mix of these, ranked by how well a document matches and how close the words are.
- **Limits:** a search is stopped after 2 seconds, or after `search_timeout_ms`, with an error and never with a part of its hits. A server also refuses an answer with more than 16 MiB of texts.
- **Search help:** the title and the best part of the text with their matches marked, facets, sorting, paging, field weights and synonyms.
- **Languages:** word forms for 28 languages, or none with `"language": "none"`.
- **The form as typed first:** with `"typed_words_first": true`, documents with `running` count more in a search for `running` than those with only `runs`. A search can turn it off with `typed_words_first: false`.
- **Accents:** they make no difference. `Jose` finds `José` and `José` finds `Jose`, also as the start or a part of a word, in a phrase or with a typo, and in every language. Results are shown as they were written.
- **Filters, counts and sorting:** by your own texts, numbers, dates and yes/no values. A search by one customer ranks by that customer's documents alone, and one whose customer has no value is refused.
- **Spelling:** `allow_typos` also finds words like the ones typed, and those with a space too many or too few, `suggest_spelling` gives a "Did you mean", and `complete` finishes the word that someone is typing.
- **Answers about a search:** `explain` says why it found nothing, `profile` where its time went, and `strict_syntax` what is wrong with how it was written.
- **All matching IDs in one call:** `searchIds` gives your database every ID that a search matches, to filter, sort and page itself.
- **Your own fields:** one list names each field and says what it is, such as `"name": "title"` or `"price": "number"`. Documents come back as they were sent. IDs are whole numbers, or texts such as UUIDs. A field that holds HTML is searched as a reader sees it. TypeScript knows from the list what a search can ask.
- **Writes:** `upsert`, `update`, `delete`, and `sync`, which makes an index match its source. `persist` waits until earlier writes survive a power loss. A rejected document is named by position and ID.
- **In your process:** libraries for TypeScript (Bun and Node.js), Python, PHP and Go, without other dependencies. Other processes can read an index while one writes to it.
- **In an Android app:** a Kotlin package with the same calls, for phones with ARM64 or x86-64 from Android 7.0, also those with memory pages of 16 KB.
- **In the browser:** `talonsearch/browser` runs the engine in a web page without a server, in Chromium, Firefox and Safari's engine. It has the calls of the other clients, and the browser keeps the documents for the next visit.
- **As a server:** the same over HTTP, on TCP or a Unix socket, with several indexes, batches of searches, `GET /health`, `GET /metrics` for Prometheus and `GET /slow` for slow searches. Web pages of other sites get no answer, unless `cors_origin` or `allowed_hosts` lets them.
- **Several indexes together:** `POST /search` and `POST /complete` search up to 64 indexes of a server as if they were one, and each hit names its index. `searchIndexes` and `completeIndexes` do it in TypeScript, Python, PHP and Go, also in process.
- **From a database:** `talonsearch serve` fills indexes from PostgreSQL, MySQL or MariaDB and follows their changes, also when another server takes over. PostgreSQL can be followed at a standby. A document can come from several tables, such as a WordPress post with its custom fields and tags, or a product with its variants: a view or a query joins them and is read every minute, or its tables are followed and a change is found within a second. Without `http` and `http_unix` it only does that, for programs that open the indexes themselves.
- **In SQLite:** an extension with `CREATE VIRTUAL TABLE ... USING talonsearch(...)`, where each field in its list is a column to read, write, compare and sort by.
- **On a web page:** `talonsearch/handler` makes a search route, with an `authorize` function that adds each visitor's filters.
- **`talonsearch` command:** `init`, `check`, `import`, `export`, `upgrade`, `sync`, `serve`, `search` and `ids`, set up by one `talonsearch.json`. `import` reads JSON, JSONL and CSV, also packed with zstd.
- **Backups:** `backup`, `list-backups` and `restore`, while an index is being served.
- **New versions:** an index that an earlier version made is built again from its own texts when `talonsearch serve` or `talonsearchd` starts, with `talonsearch upgrade`, or with `upgrade` in a client. The old one stays until the new one is whole.
- **Your documents back:** `talonsearch export`, and `StoredDocs` in Rust, get every document out of an index, also of one that an earlier version made and this one cannot search.
- **Ready to install:** the engine is in the npm package and in the Python wheels for Linux, macOS and Windows. The server is also a Docker image, `ghcr.io/bompus/talonsearch`, for x86-64 and ARM. Archives have the programs, and the library that PHP and Go load.

# Changelog

What changed for users between releases of TalonSearch.

## 0.2.0 - 2027-01-02

The first release that you can install. If you built the code of the tag `v0.1.0` yourself, run `talonsearch upgrade`, or start the server: both build an older index again from its own texts. One that ever had both the ID 0 and the ID 18446744073709551615 has to be filled again from your own data, as `v0.1.0` could mix those two up.

### Added

**Search**

- **Words in all their forms:** also exact phrases, parts of words, prefixes, typos, excluded words, one field only, and any mix of these, ranked by how well a document matches and how close the words are.
- **Languages:** word forms for 28 languages, or none with `"language": "none"`.
- **Chinese, Japanese and Korean:** `東京` finds `東京タワー`, and `서울` finds `서울특별시`.
- **Accents and possessives:** `Jose` finds `José`, and `children's shoes` finds `children shoes`, and the other way round.
- **All words or any:** `default_operator: "and"` needs every word, where any word is enough otherwise.
- **While someone types:** `complete` finishes a word, and `prefix_last_term: true` searches with the word that is not finished yet.
- **Spelling:** `allow_typos` also finds words like the ones typed, and `suggest_spelling` gives a "Did you mean".
- **The form as typed first:** with `typed_words_first`, documents with `running` count more in a search for `running` than those with only `runs`.
- **Headings:** a field marked `"heading"` counts more than text and less than a title.
- **Parts of words together:** `infix_terms` also takes needles of one letter, which match as whole words.

**Results**

- **Help for the reader:** the title and the best part of the text with their matches marked, facets, sorting, paging, field weights and synonyms.
- **Safe to show as HTML:** the text of documents around the marks is escaped. `highlight_escape_html: false` gives it as it is.
- **One hit per group:** `group_by` puts the hits with the same value together, with up to 10 from each group.
- **All matching IDs in one call:** `searchIds` gives your database every ID that a search matches, and with `include_scores: true` the best first with their scores.
- **Answers about a search:** `explain` says why it found nothing, `profile` where its time went, and `strict_syntax` what is wrong with how it was written.
- **Limits:** a search stops after 2 seconds, or after `search_timeout_ms`, with an error and never with a part of its hits. A server also refuses an answer with more than 16 MiB of texts.

**Fields, filters and access**

- **Your own fields:** one list names each field and says what it is, such as `"name": "title"` or `"price": "number"`. IDs are whole numbers, or texts such as UUIDs. A field that holds HTML is searched as a reader sees it.
- **Filters:** by your own texts, numbers, dates and yes/no values, and by `id`. `any` and `all` combine them.
- **Customers kept apart:** a search by one customer ranks by that customer's documents alone. With `"require_customer_filter": true`, an index refuses every search that names none. Reading a document by its ID is not covered, so check the customer yourself there.
- **Private fields:** a field marked `"private"` stays out of every search and suggestion, and of the documents that a search returns, unless the caller sets `include_private: true`. Reading a document by its ID returns all its fields.

**Documents**

- **Writes:** `upsert`, `update`, `delete`, and `sync`, which makes an index match its source. `persist` waits until earlier writes survive a power loss.
- **Backups:** `backup`, `list-backups` and `restore`, while an index is being served. A backup, an export or a bundle has every saved document, or fails and says why.
- **Damage is noticed:** checksums cover the files of an index, and an error names the damaged one.
- **Your documents back:** `talonsearch export`, and `StoredDocs` in Rust, get every document out of an index, also of one that this version cannot search.
- **New versions:** an index that an earlier version made is built again from its own texts when the server starts, with `talonsearch upgrade`, or with `upgrade` in a client. The old one stays until the new one is whole.

**Where it runs**

- **In your process:** libraries for TypeScript (Bun and Node.js), Python, PHP and Go, without other dependencies. Other processes can read an index while one writes to it, and see whether its writer is up to date.
- **In SQLite:** an extension with `CREATE VIRTUAL TABLE ... USING talonsearch(...)`, where each field in its list is a column to read, write, compare and sort by.
- **In the browser:** `talonsearch/browser` runs the engine in a web page without a server, and the browser keeps the documents for the next visit. A page downloads 508 KiB for English documents, or 625 KiB for 28 languages and, with `cjk: true`, for searches inside Chinese, Japanese and Korean text.
- **Ready-made files for the browser:** `talonsearch bundle` writes an index to one `.tsb` file, and `openBundle` searches it in a web page without building it again.
- **For static sites:** `talonsearch index-site` makes an index of a folder of HTML and Markdown.
- **On a web page with a server:** `talonsearch/handler` makes a search route, with an `authorize` function that adds each visitor's filters. A visitor cannot change the marks of a highlight or turn its escaping off unless you allow it.
- **In an Android app:** a Kotlin package with the same calls, for phones with ARM64 or x86-64 from Android 7.0.
- **As a server:** the same over HTTP, on TCP or a Unix socket, with `GET /health`, `GET /metrics` for Prometheus and `GET /slow` for slow searches. `docs/openapi.yaml` describes every route.
- **Several indexes together:** `POST /search` and `POST /complete` search up to 64 indexes as if they were one. `POST /msearch` runs up to 128 searches in one request, each in an index of its own.
- **Names for indexes:** an alias points at an index, so that you can build a new one and switch to it at once.

**From a database**

- **PostgreSQL, MySQL and MariaDB:** `talonsearch serve` fills indexes from them and follows their changes, also when another server takes over. PostgreSQL can be followed at a standby, and MariaDB in a Galera cluster.
- **Documents from several tables:** a view joins them and is read every minute, or a query every 15 minutes. Or the tables are followed and a change is found within a second.
- **Only some rows:** `where` picks the rows of a table that go into the index, also as they change.
- **A row that cannot be indexed** is left out and the others stay current. The log says why, and `GET /health` has the number of these rows.
- **Direct writes too:** with `"allow_writes": true`, your program can write to an index that is also filled on a timer.

**Tools**

- **`talonsearch` command:** `init`, `check`, `import`, `export`, `upgrade`, `sync`, `serve`, `search` and `ids`, set up by one `talonsearch.json`. `import` reads JSON, JSONL and CSV, also packed with zstd.
- **Ready to install:** the engine is in the npm package and in the Python wheels for Linux, macOS and Windows. The server is also a Docker image, `ghcr.io/bompus/talonsearch`, for x86-64 and ARM. Archives have the programs, and the library that PHP and Go load.

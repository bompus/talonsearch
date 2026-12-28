# Changelog

What changed for users between releases of TalonSearch.

## Unreleased

The first release.

### Added

- **Search:** words in all their forms, exact phrases, parts of words, prefixes, typos, excluded words, one field only, and any mix of these, ranked by how well a document matches and how close the words are.
- **Limits:** a search is stopped after 2 seconds, or after `search_timeout_ms`, with an error and never with a part of its hits.
- **Search help:** the title and the best part of the text with their matches marked, facets, sorting, paging, field weights and synonyms.
- **Languages:** word forms for 18 languages, or none with `"stemmer": "none"`.
- **Accents:** they make no difference. `Jose` finds `José` and `José` finds `Jose`, also as the start or a part of a word, in a phrase or with a typo, and in every language. Results are shown as they were written.
- **Filters:** by customer, status, category and year. A search by one customer ranks by that customer's documents alone, and one whose customer has no value is refused. Go cannot tell a nil `TenantID` from one that was left out, and then searches every customer: check it first.
- **Spelling:** `correct_typos` searches for the nearest word when nothing has the one typed, `suggest_spelling` gives a "Did you mean", and `complete` finishes the word that someone is typing.
- **Answers about a search:** `explain` says why it found nothing, `profile` where its time went, and `strict_syntax` what is wrong with how it was written.
- **All matching IDs in one call:** `searchIds` gives your database every ID that a search matches, to filter, sort and page itself.
- **Your own fields:** name them as you like, filter, count and sort by texts, numbers, dates and yes/no values of your own, store and return extra ones, and use whole numbers or text such as UUIDs as IDs. A field that holds HTML is searched as a reader sees it.
- **Writes:** `upsert`, `update`, `delete`, and `sync`, which makes an index match its source. `persist` waits until earlier writes survive a power loss. A rejected document is named by position and ID.
- **In your process:** libraries for TypeScript (Bun and Node.js), Python, PHP and Go, without other dependencies. Other processes can read an index while one writes to it.
- **As a server:** the same over HTTP, on TCP or a Unix socket, with several indexes, batches of searches, `GET /health`, `GET /metrics` for Prometheus and `GET /slow` for slow searches.
- **Several indexes together:** `POST /search` and `POST /complete` search up to 64 indexes of a server as if they were one, and each hit names its index. `searchIndexes` and `completeIndexes` do it in TypeScript, Python, PHP and Go, also in process.
- **From a database:** `talonsearch serve` fills indexes from PostgreSQL, MySQL or MariaDB and follows their changes, also when another server takes over. PostgreSQL can be followed at a standby. A document can come from several tables, such as a WordPress post with its custom fields and tags, or a product with its variants: a view or a query joins them and is read every minute, or its tables are followed and a change is found within a second. Without `http` and `http_unix` it only does that, for programs that open the indexes themselves.
- **In SQLite:** an extension with `CREATE VIRTUAL TABLE ... USING talonsearch(...)`, where each field in `filters` is a column to read, write, compare and sort by.
- **On a web page:** `talonsearch/handler` makes a search route, with an `authorize` function that adds each visitor's filters.
- **`talonsearch` command:** `init`, `check`, `import`, `export`, `upgrade`, `sync`, `serve`, `search` and `ids`, set up by one `talonsearch.json`. `import` reads JSON, JSONL and CSV, also packed with zstd.
- **Backups:** `backup`, `list-backups` and `restore`, while an index is being served.
- **New versions:** an index that an earlier version made is built again from its own texts when `talonsearch serve` or `talonsearchd` starts, with `talonsearch upgrade`, or with `upgrade` in a client. The old one stays until the new one is whole.
- **Your documents back:** `talonsearch export`, and `StoredDocs` in Rust, get every document out of an index, also of one that an earlier version made and this one cannot search.
- **Ready to install:** the engine is in the npm package and in the Python wheels for Linux, macOS and Windows. The server is also a Docker image, `ghcr.io/bompus/talonsearch`, for x86-64 and ARM. Archives have the programs, and the library that PHP and Go load.

# Changelog

All notable changes to TalonSearch are documented in this file.

## Unreleased

### Added

- `talonsearch backup`, `list-backups` and `restore`: save indexes to a directory while they are being served, compressed and without copying files it has already, and put one back after checking every file. The guide has a script that keeps a copy in an S3 bucket with `rclone`. `--keep` deletes old backups. Those of an index without documents, such as one that began again on an empty disk, do not count and push out none.
- Index settings `fields`, `stored`, `id_type` and `unknown_fields`: map your own field names, keep and return extra fields, and use UUIDs or other text IDs. Searches, filters and results use your names in every client. These settings need no new index.
- `update` changes only the fields you send, and `sync` makes an index match its source, over HTTP (`PATCH`, `PUT` and `/sync` routes) and in process, in TypeScript, Python, PHP and Go.
- `talonsearch.json` and the `talonsearch` command (`init`, `check`, `import`, `sync`, `serve`, `search`). `serve` fills indexes from PostgreSQL, MySQL or MariaDB, follows their changes or re-runs a query on a timer, and serves HTTP from one process.
- `talonsearch search <index> --request <file>`, or `-` for standard input, takes a whole search as JSON, with filters, facets and every other option: the body of `POST /indexes/:name/search`, read and answered as the server does.
- `talonsearch <command> --help` explains that command, with an example. It printed the whole help.
- `persist()` in every client, and `POST /indexes/:name/persist`: wait until earlier writes survive a power loss.
- `profile: true` on a search, in every client and over HTTP: the time spent in each stage and in each segment, and how much was read.
- `correct_typos: true` on a search, in every client, over HTTP and in search routes: a misspelled word that no document has is taken for a near one that fits the other words, and the response names it in `corrected`, so that a page can say "Showing results for attendance". With a filter, it is always a word of a document that the filter allows. It is off unless a search asks for it, and needs words of six letters or more. In searches made from three collections of texts, each with one misspelled word, the right document was among the first ten for 97, 70 and 96 of 100 instead of 84, 52 and 84; spelled right, for 99, 81 and 97. Those misspellings are made up and never change the first letter, which the option cannot correct. Leave it out where people search for names or product codes.
- `suggest_spelling: true` on a search, in every client, over HTTP and in search routes: `did_you_mean` in the response is the search spelled right, for a "Did you mean" link, and the results stay those of the search as typed.
- `strict_syntax: true` on a search as text, in every client and over HTTP: a sign that has no effect, such as in `@titel mug`, `mug AND`, `"mug` or `mug~3`, is an error that says where it is and what to write. Without the option, such a search still finds the words. For searches that a program or an agent writes.
- `explain: true` says why a search found nothing: the likely reason in a sentence, how many documents the filter allows, how many of them have each word, which fields were searched and which are only stored.
- `complete` in every client, `GET` and `POST /indexes/:name/complete`, and `complete=true` in a search route: the last word of a search completed while someone types it, such as `attendance pol` to `attendance policy`. The most common words come first, and only words of documents that the filter allows are shown.
- `GET /metrics` for Prometheus, and `GET /slow` for the last searches that took 100 ms or longer. Background work that keeps failing now shows up as a count.
- `client.index(name)` in TypeScript, and `fromConfig` in every client to open an index from `talonsearch.json`.
- `filterFields` in `talonsearch/handler`, to let callers filter on your own field names.
- The database sync programs accept text primary keys, joined columns and stored columns, and empty an index when its table is truncated.
- `scripts/install-local.sh` keeps any release a project has pinned.
- `serve` keeps answering while its database is down or failing over, and continues when a primary returns. An index that `talonsearch sync` filled can be served without its database too. Searches over HTTP get `503` until an index has once been filled completely from the source in the config. `GET /health` lists indexes that may be behind under `stale`. On PostgreSQL 17 and later, its replication slots can move to a standby.

### Changed

- **English indexes must be built again.** A search for `children` now finds `child`, and the other way round, as for 45 more plurals such as `women`, `mice` and `indices`. An index built before finds fewer documents for such a plural until then. Other languages and `"stemmer": "none"` are not affected.
- **A search by one customer ranks by that customer's documents.** With a filter on one `tenant_id`, how rare a word is counts only the documents of that customer, so what other customers write no longer changes that weight. On 292,404 posts of six forums, each a customer, 36.2% of the posts that people judged right are among the first 10 results, instead of 35.4%. Scores of such searches change, so check a fixed lowest score if you use one. On 10,000,000 documents, an ordinary search takes 0.01 to 0.07 ms longer, and a very wide one, such as `*in* *er*`, 2.7 ms instead of 2.3. No index has to be built again.
- The guide is one page per topic, with an [overview](docs/README.md), [a first search step by step](docs/first-search.md) and [troubleshooting](docs/troubleshooting.md).
- One search is limited to 1,024 words or substrings, 256 words in a phrase and 64 substrings required together. A larger one is refused with an error in every client and over HTTP. On 200,000 documents, a single phrase of 50,000 words used to keep a core busy for two minutes.
- Building an index from a file refuses a directory that already holds an index. It used to delete that index's unsaved changes and overwrite it, even when the file was missing or malformed. A build that fails leaves no index behind, so it can be tried again in the same directory.
- **Writes no longer wait for merges.** Moving documents from memory to disk and merging segments now happen in the background, and waiting for the disk no longer holds up searches or other writes. With 800,000 documents and constant writes, the longest wait for a write fell from 2.7 seconds to under 30 ms.
- `upsert` and `delete` take one document or many in every client and return a count. They replace `upsertBatch`, `deleteBatch`, `upsert_batch`, `delete_batch`, `UpsertBatch` and `DeleteBatch`. Go's `Upsert` and `Delete` accept your own structs and string IDs.
- Go uses the same class names as the other clients: `NativeIndex` is now `TalonNativeIndex`, `Client` is `TalonHttpClient` (made with `NewTalonHttpClient`) and `HTTPError` is `TalonHttpError`.
- `upsert` picks the write path from the batch size, so callers no longer need `ingestSegment`, `flush` or `compact`.
- A rejected document is named by position and ID, with the likely field when a name is misspelled.
- `talonsearch-mysql-cdc` stops on a `tenant_id` or `year` it cannot read instead of indexing 0.
- `authorize()` in `talonsearch/handler` must return a value for every filter field it names. A missing one is now an error; it used to fall back to the caller's own value. Mixing filter fields with `limit` in one object is an error too, because the fields were ignored.
- `talonsearch-pg-cdc` stops when its replication slot was dropped or recreated after its saved position. It used to continue and silently skip the changes made in between.
- PHP installs without Composer must also load `src/JsonBatches.php`.

- Many searches are faster, with the same results. On 200,000 documents: sorting by ID or year 7 to 12 times, one field 100 times or more, two-letter substrings 20 times, field weights 80 times, excluding a word 5 times, wide prefixes such as `o*` 6 times, two substrings together 2 to 3 times, and facets 3 times.
- Phrases and searches for several words are faster on large indexes, with the same results. On 10,000,000 varied documents in 24 segments, on 24 threads, a phrase of common words takes 0.32 ms instead of 2.46 ms, and two words 0.18 ms instead of 0.87 ms. Searches for one word, a prefix or a typo take as long as before.
- On Linux x86-64, stored documents are packed and read with the zstd of Bun. On ordinary text, building an index takes about a third less time, and a search through the server that returns 20 documents about 45% less. Indexes are about 1% larger. Existing indexes need no rebuild, and builds with and without it read the same files. `zstd` in `buildInfo()` and in `GET /metrics` says which one is in use.
- **The server uses a third of the memory** once searches for part of a word, a prefix or a typo have run: 180 MiB instead of 550 on 10,000,000 documents in 24 segments. Five seconds after 100,000 documents were written to it, it holds 300 MiB instead of 1,230. The servers and sync programs now use the memory allocator of Bun, which gives freed memory back sooner. `MIMALLOC_ALLOW_THP=2` makes bulk writes a fifth faster for about 100 MiB more. Searches take as long as before, except the first one for part of a word after a start, which took 28 ms instead of 18. Indexes from earlier builds work without a rebuild. When several programs read one index, update the readers before the writer: an older reader misses title words over 256 bytes in segments that a new writer saved.
- `talonsearchd` and `talonsearch serve` name the address when it is already in use, and say what to do.
- A server no longer takes a Unix socket path from another one that is still running. It stops and says so; before, new connections of the first server went to the second, with their writes. A socket left by a stopped server is still replaced. For this, a server keeps an empty file beside its socket, named like it with `.lock` at the end, which stays there.
- On Windows, a server given a Unix socket path stops with an error. It used to say `READY` without listening there.
- The server gives back the memory of a large request also when the connection ends with it. After 128 requests of 32 MiB, sent 32 at a time, it held 772 MiB for as long as it ran; now it holds 4.5 MiB a few seconds later.
- `talonsearch import`, `sync` and `restore` say to send documents to the server or to stop it when an index is open for writing elsewhere. They suggested a read-only function of the library.
- `talonsearch sync <index>` for an index without a `source` names the command that makes it match a file.
- `msearch` says which request of a batch cannot be read, and why, with the nearest name for a misspelled option.
- With port 0, the start message of the server gives the port it got.
- A read-only server answers `flush` and `compact` with 403 and `read_only`, like `persist`, instead of 500.
- **Building an index takes up to an eighth of the memory, and 10 to 20% less time.** On 12 threads, 10,000,000 documents take at most 890 MiB instead of 7,180, and 10.0 s instead of 12.4; 1,000,000 take 740 MiB instead of 1,560, and 1.01 s instead of 1.18. Merging segments takes a third less memory. The index is the same, byte for byte.
- Building an index with your own field names, text IDs or stored fields takes less time and memory. On 12 threads, 1,000,000 documents take 1.6 s instead of 2.3, and at most 580 MiB instead of 850; 10,000,000 take 16 s instead of 59, and 790 MiB instead of 1,060. The index is the same, byte for byte. When several documents in the file are bad, the error now always names the first line with one.
- `stats` gives `documents`, the number of documents that a search can find, on disk and in memory. `meta.doc_count` leaves out those in memory, so a new index looked empty.
- `POST` searches take the short option names of `GET` too: `exact_total`, `facets` and `proximity`. For a misspelled option, the server names the right one, also inside a structured `query`. A value of the wrong type is named even beside a list of states, which used to get the blame.
- Searches on an index with text IDs (`"id_type": "string"`) are faster, with the same results. For 20 results, 200,000 documents take 0.0136 ms instead of 0.0178, and 10,000,000 take 0.130 ms instead of 0.199; for 100 results on the larger one, half the time. Searches that return whole documents take as long as before.
- The in-process TypeScript client refuses unknown options and names the right one: `openOrCreate(dir, { stored })` says to write `{ schema: { stored } }` before anything is created, and `search(q, { facets: true })` suggests `need_facets`. Both were ignored. `sync` does the same in process and over HTTP, where `filters` in place of `filter` made it cover the whole index. Options and filters must be plain objects, since what an object of a class inherits could go unnoticed or be left out over HTTP, and a filter value that JSON would drop, such as `NaN`, is an error.
- **Search routes refuse a misspelled `authorize`.** `createTalonHandler` and `createTalonNodeHandler` ignored options they do not know, so `authorise` left a route without its filter. They now throw when the handler is made, also when `authorize` is not a function or the options are not a plain object. A search whose `authorize` returns nothing, `false`, a tenant that is `NaN` or anything else that is not a `Response` or a plain object is an error; it used to run without the filter. Return `{}` to add none.
- **When `authorize` in a search route fails, the reason goes to `console.error` and never to the caller.** The caller always gets a general 500. When it throws, the log has the error with its stack; when it returns something that cannot be used, what is wrong and the name of the field, but not its value. Nothing was logged before, and some reasons went to the caller with a 400: the text of a `TypeError`, a wrong `limit`, and a filter field or value that the index refuses.
- A search route answers 500 when its server cannot be reached, and `console.error` gets the error. It answered 400 with the text of the error, as if the caller had made a mistake, and nothing was logged. Other failures of a search are logged too.
- `TalonHttpClient` in TypeScript names the right option for a misspelled one, before it sends a search. A misspelled `baseUrl` was ignored, and the client used `http://127.0.0.1:7700`.
- **A search whose tenant has no value is refused.** `{ filter: { tenant_id: user.tenant } }` returned every tenant's documents when `user.tenant` was `undefined` or `null`, or `NaN` over HTTP. It is now an error in every client and in the server, also under your own name for the tenant, in lists and in `sync`. Leave the key out to search every tenant. Other filters can still be left `undefined`. Go cannot tell a nil `TenantID` from one that was not given, so check it first. The server and `talonsearch/handler` also refuse `tenant_id=` without a value and a filter that is repeated in the query string. An index whose `fields.tenant_id` is `status`, `category` or `year` is refused, as the guide says; empty ones could not be told apart.
- PHP: `search` and `msearch` refuse unknown options and name the right one. `['tenant_id' => 7]` outside `filter` was ignored, and searched every tenant.
- Searches with two typing mistakes allowed (`enviroment~2`) take about a quarter less time: 1.51 ms instead of 2.03 on 292,404 forum posts.
- Searches that find many documents with equal scores are faster on indexes of several segments, with the same results. They no longer unpack stored documents to put those in order. A search for 20 IDs is 5 times as fast on 1,000,000 documents in 3 segments, and 2.6 times on 10,000,000 in 24.
- `min_infix_len` has no effect any more and is still accepted. Substring searches need nothing stored for them.
- Writing documents is faster. In process, one small document takes 0.003 ms instead of 0.021, and one of 660 bytes 0.010 ms instead of 0.024. Sending the server 100,000 documents, 1,000 at a time, takes 0.57 s instead of 0.74. Highlighted snippets are 1.2 times as fast.
- `total_hits` without `need_exact_total` can now be lower than the full count for searches in one field, searches with field weights and exclusions, as it already was for plain words.
- The README banner, social preview and scorecard charts use larger text, and the banner says that TalonSearch runs in an app or as a server and syncs from PostgreSQL and MySQL.

### Fixed

- A search for a prefix, a part of a word or a typo that ran at the moment of the first write into an index of one segment could return a document twice or results out of order. The moment was far shorter than a millisecond.
- A search with a typo, such as `backpak~1`, has highlighted snippets, and `explain` names the words that a prefix, a part of a word or a typo stood for. It gave no snippet, and an explanation without words.
- Building an index from a file refuses a line it cannot read also when a later line has the same ID. It was left out without an error.
- A word that is in a title or code more than 255 times no longer counts as being in the body too, in an index built from a file or merged.
- `createTalonHandler` takes what `client.index(name)` returns. It asked the server for an index called `undefined`.
- An excluded word with punctuation after a quoted phrase, as in `"red mug" -e-mail`, leaves out documents with `e` or `mail`, as after other searches. It looked for `email`.
- A search route over an index in the same process answers a wrong filter value from a caller with 400, as one with a server does, and no longer with 500 and an entry in the log.
- **After an `ALTER TABLE` on MySQL or MariaDB, another column's text could be indexed without an error,** when a column was dropped and another added. `serve` now reads the tables again when a change no longer fits the columns it knows, where it stopped if only their number had changed; `talonsearch-mysql-cdc` stops. Not every such change can be noticed: the guide says what to do when you replace, rename or move an indexed column.
- **TypeScript checks the ID in the field that `fields.id` names,** in process. It checked a field called `id`, so a number above `Number.MAX_SAFE_INTEGER` in another ID field was stored rounded and could replace another document. `TalonHttpClient` does not know the schema, so the server makes this check for it; an older server still checks nothing. For larger IDs, use an index with `id_type: "string"`. Other clients keep all 64 bits.
- A stored field called `id` that is not the ID can be null. The TypeScript clients refused the document.
- `talonsearch/native` type-checks in a project without the types of Node.js or Bun.
- The TypeScript types accept `highlight_body` in structured `infix` and `infix_terms` queries, which already returned snippets.
- Quoted phrases and typo searches stay in the field they name: `@title "paid leave"` and `@title leave~1` also found documents that had the words only in the body. Phrase and fuzzy queries in JSON take `field_mask` too.
- Quoted phrases follow `field_weights`. They were ranked with the weights of the index, and found in fields that the search gave the weight 0.
- Greek words that end in sigma are found in any form: `ΟΔΟΣ` and `οδος` are one word. Searching for the capitals found nothing before. Build indexes with Greek text again to apply this to documents already in them.
- A search for part of a word in `@title` or `@code` alone could match a word that is only in the body, when both share a word form and the document was saved to disk.
- Searches for part of a word missed some documents that were saved to disk: titles and codes with letters outside ASCII, such as `Zürich`, words over 256 bytes, and two-letter searches in titles and codes on an index with `min_infix_len: 3`.
- **Searches for a prefix, part of a word or a typo gave different results before and after a merge.** They find every form of a matching word: `leavin*` matches `leaving` and also finds `leave`. That worked only for documents saved in the same segment as one with `leaving`. They now find the same documents, with the same count and order, wherever those are stored. A prefix now stands for every word that starts with it, not only the first 4,096 of each segment, so a very short one no longer misses documents. It takes longer where that is very many words. In these searches and in searches for words, sorted by ID or year, documents in memory now have the score 1, as others do. Several parts required together in `@title` are found 1.4 times as fast.
- A search for one letter from a to z, or one digit, inside words, sent as JSON, found documents in memory only. It now finds nothing, as for documents on disk.
- A snippet could miss a phrase that starts with a repeated word, such as `"red red blue"` in "red red red blue".
- Replacing or deleting a document many times in a row lowered the scores of its words, and could change the order of results, until the changes moved from memory to disk.
- SQLite: `LIMIT -1`, which means no limit, returned no rows.
- SQLite: a row's columns, score and snippet always come from the version of the document that matched. A write between the search and reading the columns could change them, or make them NULL, for a `MATCH` with a row ID.
- **A search could return another tenant's document.** If a document in memory was replaced between matching and building the result, the search returned the new version, even one outside its filter. It now returns the version that matched.
- **Replaced and deleted documents coming back.** After an index restarted with changes still in its log, flushed them and restarted again, older copies of those documents could reappear in results. Rebuild an index that may have been affected.
- **Memory use of wide substring searches.** A short query of substrings that match very many different words could take gigabytes. It now takes a few bytes per document, and is faster.
- Documents with equal scores come back in the same order every time.
- Documents added in small batches missed the bonus for close words in searches with field weights or limited to one field, and equal scores among them could repeat across pages.
- In indexes of more than 8 million documents, a word that every document has scored zero, so weighted searches for it found nothing.
- Equal scores from different index segments could put the wrong document first, and an "any of these words" search could give the bonus for close words to documents that lack one of the words.
- Documents whose words sit close together could be missing from the first page. Their bonus only went to about 64 candidates, which affected searches with an exact total, facets or field weights, and searches with three or more words. Some of those now take up to about 1 ms longer on 200,000 documents.
- **Wrong results in Bun's in-process client.** After several thousand searches, `TalonNativeIndex` could go on using an earlier query, or an earlier `status` or `category` filter, and return its results. Node.js, HTTP and the other languages were not affected. `tenant_id` and year filters were always applied correctly.
- Bun's in-process client keeps long queries, filters and requests in memory until the engine has read them. Nothing guaranteed that before.
- `talonsearch-pg-cdc` stopped when a change left out a large value the index did not hold.
- A malformed database URL no longer shows part of the password in the error.
- `talonsearch-mysql-cdc` indexed `DECIMAL`, binary `JSON`, `TIME` and `TIMESTAMP` columns as unreadable or empty values when a row changed after the first copy.
- A TypeScript library that emits declarations can export a `TalonNativeIndex` it opened without writing out its type. The compiler used to stop with error TS2883.

## 0.1.0 - 2026-12-21

Initial release.

### Added

- Core Rust search engine (`talonsearch-core`) with BM25F ranking, index- and query-time field weights, title-weighted proximity, exact and slop phrases, prefix/infix/fuzzy matching, boolean exclusion, single-field scopes, Roaring IN/NOT-IN ACL filters, custom sorting, facets, customizable snippets, score explanations, 18 Snowball stemmers, synonyms, pagination (`offset`, `include_docs`), lazy block-indexed dictionary opens, single-writer locking, auto-flush, tiered compaction, and durable WAL updates.
- Shared-memory live reader mode (`open_read_only_live`) for zero-IPC reads alongside a single writer.
- Multi-index HTTP/1.1 daemon (`talonsearchd`) over TCP and Unix sockets with search, parallel `/msearch` batching, bulk segment ingest, batch document fetch/delete, flush, compaction, and index stats.
- Native C-ABI and zero-dependency Node-API library (`talonsearch-ffi`) serving both Bun (`bun:ffi`) and Node.js (`process.dlopen`) from one shared binary.
- Pure-Rust PostgreSQL `pgoutput` logical-replication CDC streamer (`talonsearch-pg-cdc`) with `SCRAM-SHA-256`, TLS, streaming `COPY` backfill, per-table index isolation, soft-delete/filter rules, failover slots, and durable LSN checkpoint resume.
- Pure-Rust MySQL and MariaDB Binlog v4 row-based CDC streamer (`talonsearch-mysql-cdc`) with `mysql_native_password`/`caching_sha2_password`, TLS, `INFORMATION_SCHEMA` introspection, consistent-snapshot backfill, per-table index isolation, soft-delete rules, and durable binlog checkpoint resume.
- Zero-dependency loadable SQLite virtual-table extension (`talonsearch-sqlite`) supporting `USING talonsearch(...)`, `MATCH`, BM25F scoring, snippets, pushed-down filters, transactional writes, and `ro_live` shared-memory sync.
- Zero-dependency TypeScript package (`talonsearch`, `talonsearch/handler`, `talonsearch/native` with a static `"bun"` export condition for Bun AOT `--compile --trim`) with typed `TalonHttpError` and Fetch/Node framework handlers.
- Zero-dependency PHP (`ext-ffi` + `ext-curl` TCP/UDS), Python (`ctypes` + stdlib TCP/UDS), and Go (pure-Go TCP/UDS + runtime-loaded `NativeIndex` FFI) client libraries.

# Troubleshooting

Find the message or the symptom, then do what is under it. Every message that the command prints starts with `talonsearch:`.

## Is the server running?

```bash
curl http://127.0.0.1:7700/health
```

An answer that starts with `{"ok":true` means it is, and `indexes` lists what it serves. Names under `stale` may be behind their database. This is the default address; yours is under `http` in `talonsearch.json`.

`Could not connect to server` means that nothing listens there. Start it with `talonsearch serve`, and read what it prints.

## Starting

### `cannot read talonsearch.json: No such file or directory`

The command reads `talonsearch.json` from the folder you are in. Go to the folder that has it, name it with `--config <file>`, or make one with `talonsearch init`.

### `no index ... in the config; it has ...`

The name after the command is not in `talonsearch.json`. The message ends with the names that are.

### `127.0.0.1:7700 is already in use`

Another program listens there, often a `talonsearch serve` that still runs. Stop it, or give this one another address under `http` in `talonsearch.json`.

### `is already open for writing in another program`

One program writes to an index at a time. While `talonsearch serve` runs, send documents to it [over HTTP](documents.md), or stop it before you run `talonsearch import`. To only search the index beside it, [open it read-only](config.md#opening-an-index-from-the-file-in-your-process).

## Loading documents

### `unknown field ...; did you mean ...?`

A document has a field that `fields` does not name. The message says which line and which document. If it is a typing mistake, correct it. Otherwise add the field to `fields`, with [the word for what it is](fields.md#the-words): `"keep"` if you only want it back.

### `missing required field` with `id`

Every document needs an `id` that no other document in the index has. If yours has another name, say so: `"fields": { "product_no": "id" }`.

### `must be a non-negative whole number`

IDs are whole numbers unless `fields` says otherwise. For IDs such as `a-1`, write `"id": "text_id"` there, delete the folder of the index in `talonsearch-data`, and import again. `is not a number` means the same for the ID column of a table: change `fields`, then run `talonsearch sync <index> --rebuild`.

### `was built with a different setting ...`

You changed a setting in `talonsearch.json` after the index was made, and the message names the setting. Settings are fixed when an index is created. Delete the folder that the message names and import the data again. For an index with a `source`, run `talonsearch sync <index> --rebuild` instead.

### `the index has format ..., and this version of TalonSearch searches only format ...`

The index was made by an earlier version of TalonSearch, which divides texts into words in another way. Searches would miss documents, so it is not opened. `talonsearch serve` and `talonsearchd` build it again when they start. By hand:

```bash
talonsearch upgrade products     # or the folder of an index that your program opens
```

It needs nothing but the index. [Moving to a new version](backups.md#moving-to-a-new-version) says how long it takes, what room it needs, and what a program calls.

### `was made before the format of TalonSearch changed`

This version cannot read the index. Export its documents with the version that made it, and import them with this one: [When the format has changed](backups.md#when-the-format-has-changed). An index with a `source` only needs `talonsearch sync --rebuild <index>`.

### `was made by an earlier version of TalonSearch and is being built again`

The server does what the message above says. Searches of that index get `503` with the code `index_upgrading` until it is done, and the others answer. With the code `index_outdated`, this server does not do it: it only reads (`--read-only-live`), or it failed and its log says why.

### `the index was made by a later version of TalonSearch ...`

This version cannot read it, not even to export its documents. Use the version that made it, or a later one.

### `the sync received no documents and would delete all ...`

You asked to replace everything with an empty file or an empty query, which usually means that something went wrong before. Nothing was deleted. If the index should really be empty, add `--allow-empty` ([in your own program](documents.md#making-an-index-match-its-source): `allowEmpty`).

### `... documents of this sync could not be written`

A batch of the sync failed on the side of the index, for example because the disk was full. Nothing was deleted. Send that batch again and then commit, or start a new sync. The error of the batch says what went wrong.

### `a batch of this sync is still on its way`

The commit came before a batch was done, for example after the program gave up waiting for it. Nothing was deleted. Wait for the answer to each batch, and commit then.

### `the disk could not save the log of the index`

`persist()`, the end of a sync, or a write to a full memory could not put what was written on the disk, over HTTP as `500`. The cause follows, such as `No space left on device` or `Input/output error`. TalonSearch has tried twice, the second time with a new file.

Searches still find those writes, and new writes are taken, but a power loss would undo everything since the last `persist()` that worked. Free some space, or check the disk, and call `persist()` again: once it works, all of it is saved. A restart in between changes nothing about that.

If the message says that a part is lost already, the index takes no writes until it is opened again. Then write again what came after the last `persist()` that worked.

## Following a database

Run `talonsearch check` first. It reads three rows from each source, changes nothing, and shows an `error` for each source that cannot be read. Of a `query` or a view it reads all rows, to find an ID that comes twice.

### `environment variable DATABASE_URL is not set`

The `url` of the source starts with `$`, so it is read from the environment. Set the variable in the shell or service that runs `talonsearch`.

### `Connection refused`

No database answers at the address in `url`. Check the host and the port, and that the database is running.

### `relation "..." does not exist`

The table is not in that database, or it is in another schema. Write the schema too: `"table": "shop.products"`.

### `permission denied to start WAL sender`, or `live sync needs wal_level=logical`

PostgreSQL only sends its changes when it is set up for that. [What each database needs](config.md) is under "Sources". If you cannot change the database, add `"every": "15m"` to the source: the table is then read again every 15 minutes.

### `MySQL must run with GTIDs`, `REPLICA IDENTITY FULL`, or another problem with `follow`

`talonsearch check` lists all that is missing, each with the setting or the statement for it. [Within a second](several-tables.md#within-a-second) has the settings.

### `... returns the ID ... more than once`, or `a text ID`

A join without `GROUP BY` gives a row for each variant or field. A text ID is not shown, because it can be an email address: `SELECT id FROM (your query) q GROUP BY id HAVING COUNT(*) > 1` lists them. Put the rows of an ID together, or use a subquery for each field, as in [these views](several-tables.md). With `follow`, the document stays as it was until then, and `GET /health` lists the index under `stale`.

### `this server's binlog has only what is written here`

The database is an async replica, or a MySQL/Percona Galera node with `log_slave_updates = OFF`. Set `log_slave_updates = ON` in its configuration file and start it again, or connect to the server that takes the writes. (MariaDB Galera with `log_bin = ON` already logs Galera writesets even when `log_slave_updates = OFF`, provided the login has `SLAVE MONITOR` so TalonSearch can confirm no async replication channels are configured.)

### `the replication slot ... belongs to the database ...`

PostgreSQL keeps a slot for one database, but its name counts for the whole server. The `slot` in the source is taken by another database, or by another program. Remove `slot`, and the source gets a name of its own, or set one that is free: `SELECT slot_name, database FROM pg_replication_slots` lists those in use.

### `is filled from its database; change the data there`

An index with a `source` refuses writes over HTTP by default, with the code `read_only`. Change the row in the database, and the index follows. If you use a timed source (`every`, or `query` without `follow`) and want to push real-time document updates over HTTP between timer runs, set `"allow_writes": true` on the `source` in `talonsearch.json`.

### `has not been filled from its database yet`

The first copy of the table is not complete, so searches get `503` with the code `index_filling`. Wait, or read what `talonsearch serve` prints if it takes longer than you expect.

## Searching

### ``has not been built; run `talonsearch sync` or `import` ``

The index is in `talonsearch.json`, but holds nothing yet (also `it has not been built yet` from `backup`). Import a file, or start `talonsearch serve` if it has a `source`.

### `index '...' not found`

The server has no index with that name. `curl http://127.0.0.1:7700/indexes` lists those it has.

### `unknown filter field ...`, or `unknown query parameter ...`

You can filter by a `filter`, `number`, `date` or `customer` of [`fields`](fields.md). The message lists their names. In a query string, a misspelled option gives one of these messages too.

### A document I expect is not found

- Search with [`explain: true`](searching.md#why-a-search-found-nothing). When nothing is found, the response says why.
- Look at it: `curl http://127.0.0.1:7700/indexes/products/documents/1`. If it is there, the filter or the words do not match it.
- A field is only searched when `fields` calls it a [`title`, `code`, `text` or `html`](fields.md#the-words).
- A word is found in all its forms, but not by a part of it: `mug` does not find "mugshot". [`mug*` and `*shot*`](searching.md#query-syntax) do.

### Too many documents are found

- Words are joined with OR, and the documents that have more of them come first. Write `enamel AND mug` to ask for both.
- After `@`, only `@title`, `@code`, `@text` and the [name of a field](searching.md#query-syntax) choose where to search. A misspelled one, such as `@nme mug`, is searched as a word. With [`strict_syntax: true`](searching.md#checking-the-syntax) the search is refused instead, and the error names the right field.

### Results have only an ID and a score

Add `include_docs: true` to the search.

### A search route answers `500`

Your `authorize` function threw an error, returned nothing, or returned a filter without a value or with a name that the index does not have. The visitor does not see the reason; it is in the log of your server. See [customers who share an index](fields.md#customers-who-share-an-index).

### `... is damaged`, or `the stored text of document ... cannot be read`

A file of the index is not as it was written, for example because of a failing disk. Each file has checksums, which are compared when a part of it is first read, and again by `compact` and by a program that opens the index later. A part that the disk damages while an index is open, after it was read, is noticed only then. A request that needs a damaged part gets this error, over HTTP as `500` with the code `index_damaged`, and never an answer that leaves something out. Other requests go on as before. The message says what to do:

- **Lists of words, or `roaring.bin` for filters:** run `POST /indexes/:name/compact`, or `compact()` in a program. It makes the files again from the documents.
- **Stored documents:** write them again, or run the sync again if the index is filled by one without a filter. The message names one document, and up to seven others that are stored with it can be damaged too. With text IDs, the number in the message is not the ID, so sync or restore the whole index.
- **Anything else:** the index may not open at all. [Restore a backup](backups.md), or delete the index and build it again.

Check the disk too, before it damages more.

### A search is slow

See [Finding slow searches](slow-searches.md).

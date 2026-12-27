# Adding and changing documents

| Call                  | HTTP                                         | Notes                                               |
| --------------------- | -------------------------------------------- | --------------------------------------------------- |
| `upsert(docs)`        | `POST /indexes/:name/documents`              | Replaces the whole document                         |
| `update(id, changes)` | `PATCH /indexes/:name/documents/:id`         | Changes only what you send; `null` clears a field   |
| `update(docs)`        | `PATCH /indexes/:name/documents`             | Each document carries its ID; returns `missing` IDs |
| `delete(ids)`         | `DELETE /indexes/:name/documents`            | Ignores IDs that are not stored                     |
| `sync(docs)`          | `PUT /indexes/:name/documents`, or a session | Afterwards the index holds exactly these documents  |

- **Many documents:** pass a list or anything you can loop over, such as a generator over a database cursor. TypeScript over HTTP also takes async iterables; Go takes slices, and `BeginSync` for streaming. Large inputs are sent in batches. Each batch is written completely or not at all, also when the program or the computer stops halfway.
- **You don't choose a write path:** small batches go through the write-ahead log and large ones become an index segment directly. `flush` and `compact` exist for benchmarks and special cases.
- **Writes that must survive a power loss:** a finished write survives a crash of the program, but a power loss can undo the last few seconds. Call `persist()` (Go: `Persist`) after a write that matters. It returns once everything written before it is on disk. Calls that arrive together share one disk sync, and other writes and searches go on meanwhile. `sync` does this on its own when it finishes.
- **Updating a joined field:** to change one part, send every part, or list the parts in `stored` so the engine can rebuild the text.

## The calls in each language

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

## Making an index match its source

```ts
const report = await products.sync(allRows()); // { written: 12, unchanged: 48210, deleted: 3 }
```

The same from a file or a database, or over HTTP:

| The documents are in           | Use                                                                   | To let it empty the index |
| ------------------------------ | --------------------------------------------------------------------- | ------------------------- |
| Your program                   | `sync(docs)`                                                          | `allowEmpty`              |
| A file                         | `talonsearch import <index> <file> --replace`                         | `--allow-empty`           |
| A PostgreSQL or MySQL database | `talonsearch sync <index>`, for an index with a [`source`](config.md) | `--allow-empty`           |
| An HTTP request                | `PUT /indexes/:name/documents`, or a session                          | `allow_empty`             |

- Unchanged documents are skipped, so running it often is cheap.
- Nothing is deleted until every document has arrived. If the source fails partway, the old documents stay.
- An empty source is refused unless you pass `allowEmpty`, because it usually means a broken query.
- `filter` limits what may be deleted: `sync(rows, { filter: { account_id: 7 } })` replaces one customer's documents. Every document sent must match the filter.
- If something else writes or deletes a document during a sync, that newer version wins.
- A sync limited by `filter` cannot replace a document that belongs outside it.

Over plain HTTP, small sets fit in one `PUT` (up to 64 MiB). For more, open a session: `POST /indexes/:name/sync`, then `POST /indexes/:name/sync/:id` for each batch, then `POST /indexes/:name/sync/:id/commit`. If a batch gets an error, send it again before you commit, or its documents count as missing. After a batch that could not be written, for example because the disk was full, the commit is refused and deletes nothing until that batch has arrived. An index has one open session; starting another replaces it.

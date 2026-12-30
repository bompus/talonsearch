# `talonsearch.json` and the `talonsearch` command

One file describes every index, and each client can open it too.

```json
{
  "data_dir": "./talonsearch-data",
  "http": "127.0.0.1:7700",
  "indexes": {
    "products": {
      "fields": {
        "name": "title",
        "summary": "text",
        "description": "text",
        "status": "filter",
        "price": "number"
      },
      "source": { "url": "$DATABASE_URL", "table": "products", "soft_delete": "deleted_at" }
    },
    "orders": {
      "fields": { "customer_name": "title", "reference": "code" },
      "source": {
        "url": "$DATABASE_URL",
        "query": "SELECT o.id, o.reference, c.name AS customer_name FROM orders o JOIN customers c ON c.id = o.customer_id",
        "every": "5m"
      }
    }
  }
}
```

| Command                                     | What it does                                                                           |
| ------------------------------------------- | -------------------------------------------------------------------------------------- |
| `talonsearch init [table...]`               | Drafts the file, from the database in `--url` or `$DATABASE_URL` when there is one     |
| `talonsearch check [index...]`              | Shows three rows from each source as they would be indexed. Writes nothing             |
| `talonsearch import <index> <file>`         | Loads `.jsonl`, `.json` or `.csv`. `--replace` also deletes documents the file lacks   |
| `talonsearch index-site <dir>`              | Indexes static HTML and Markdown pages into `--out`, `--ndjson` or `--json`            |
| `talonsearch export <index> [file]`         | Writes every document as JSONL, also of an index that an earlier version made          |
| `talonsearch bundle <index> <file>`         | Writes a single-file read-only binary bundle (`.tsb`) for `talonsearch/browser`        |
| `talonsearch upgrade [index...]`            | Builds indexes that an earlier version made again, as `serve` does when it starts      |
| `talonsearch sync [index...]`               | Makes indexes match their sources once. `--rebuild` applies changed settings           |
| `talonsearch serve`                         | Creates the indexes, keeps sources in sync, and serves HTTP                            |
| `talonsearch search <index> <query>`        | Runs one search. `--request <file>` takes a whole one as JSON                          |
| `talonsearch ids <index> <query>`           | Prints the IDs of all matching documents, one on each line                             |
| `talonsearch backup <dir> [index...]`       | Saves indexes to a directory, also while they are being served ([backups](backups.md)) |
| `talonsearch list-backups <dir> [index...]` | Lists the backups in a directory ([backups](backups.md))                               |
| `talonsearch restore <index> <dir>`         | Checks and puts the newest backup (or `--at`) in place ([backups](backups.md))         |

Results are JSON on stdout and messages go to stderr. The exceptions are `ids`, `export` without a file, and `serve`, which prints the line `READY` on stdout once it answers, or, [without a listener](#following-without-a-server), once every index is filled. A command that fails exits with status 1. So does one with an option that it does not use. `talonsearch <command> --help` explains one command, with an example.

**Search with filters, facets and the rest:** `--request` reads the body of `POST /indexes/<index>/search` from a file, or from standard input with `-`. Names, defaults, results and errors are those of the server, but no server has to run. It takes the place of the query and of `--limit`; giving both is an error.

```bash
echo '{"q":"mug","filter":{"status":"active"},"limit":5}' | talonsearch search products --request -
```

`talonsearch import` accepts up to 1 GiB per JSONL line or CSV record after decompression, excluding the final line break. A quoted CSV field can span several lines within that limit.

**Packed files:** `talonsearch import products products.jsonl.zst` reads a file that is packed with zstd, without unpacking it to disk first. So does building an index from a file in the clients (`buildAndOpen`).

**Getting documents out:** `talonsearch export products products.jsonl.zst` writes all of them as you sent them, from which `import` makes the same index again. Without a file they go to stdout. It saves one moment, also while the index is being served, and takes the folder of an index in place of a name, so it needs no `talonsearch.json`. On Linux and macOS only you can read a new file, and one that `--force` replaces keeps its access rights. If a document is damaged, it is named, the others are still written, and the exit code is 1.

**Pre-built browser bundles:** `talonsearch bundle products index.tsb` (or `-o index.tsb` / `--out index.tsb`) compacts live documents into a single read-only `.tsb` file that `TalonBrowserIndex.openBundle()` loads in a browser without re-indexing. Like `export`, it accepts a named index or an index directory and works without mutating the source index. Export is create-only: it refuses existing files, symlinks, and paths inside the source index directory, and indexes with `private` fields are refused so private text is never shipped to browsers.

**CSV:** the first line names the fields, and an empty cell means no value. CSV has no types, so every value comes back as text: `12.34` becomes `"12.34"`. A `number` or `date` can be filtered and sorted by all the same. Use JSONL to keep numbers, yes/no values and lists.

**Settings:** `data_dir` (relative to the file; names in it that begin with a dot, such as `.products.rebuild`, belong to the command, which may delete them), `http` (`"none"` for no TCP), `http_unix` ([neither](#following-without-a-server) only follows), `cors_origin` and `allowed_hosts` ([web pages and proxies](http-api.md#web-pages-and-proxies)), `slow_ms` and `slow_words` ([slow searches](slow-searches.md)), `search_timeout_ms` ([the most time that a request may search](searching.md#limits), `2000` when left out), and `indexes`. Each index takes [`fields`](fields.md), its [other settings](fields.md#other-settings) and an optional `source`. A text setting or a source `url` starting with `$` is read from the environment, so passwords stay out of the file.

**Memory:** a server keeps freed memory for a second, so that writes that follow each other are fast. To give it back sooner, start it with `MIMALLOC_PURGE_DELAY=100` (milliseconds) in its environment.

**Sources:**

| Setting               | Meaning                                                                                                                                                                                                          |
| --------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `url`                 | `postgres://`, `mysql://` or `mariadb://`                                                                                                                                                                        |
| `table`               | Follows the table: each commit reaches the index as it happens. A view is read every minute, or as `every` says                                                                                                  |
| `query`               | Any `SELECT`, for joins and computed columns, with one row for each ID, or the name of a `.sql` file with it. Run again every 15 minutes, or as `every` says                                                     |
| `follow`              | With `query`, or a view in `table`: the tables that it reads, each with its column that has the ID of the document. Their changes reach the index within a second ([example](several-tables.md#within-a-second)) |
| `every`               | `30s`, `15m`, `6h` or `1d`. With `table`, re-reads it on a timer instead of following it. With `follow`, how often everything is compared too, every 15 minutes by default                                       |
| `allow_writes`        | With a timed source (`every`, or `query` without `follow`): `true` lets HTTP `POST`/`PATCH`/`DELETE /documents` update the index immediately between timer runs. Full `/sync` and index deletion stay refused    |
| `soft_delete`         | A column marking deleted rows: any value except NULL, empty, `0`, `false` or `no`                                                                                                                                |
| `slot`, `publication` | PostgreSQL names to use. By default `talonsearch_shop` for a database `shop`, and `talonsearch`. Give each search server its own `slot`                                                                          |

Following needs logical replication, for a `table` and for `follow` alike. On PostgreSQL that is `wal_level = logical` and a role with `REPLICATION`; `serve` creates the slot and the publication. The `url` can also be that of a [standby](several-servers.md#taking-the-load-off-the-primary). Name your standbys in `synchronous_standby_names`: with `*`, or `talonsearch`, which is the `application_name` of its connections, an index would count as a copy of the data, so `serve` refuses to follow and says so. It also looks before each position that it reports, so when the setting changes while it follows, no later commit counts as safe because of the index. Only a commit that already waited for a standby at that moment can be released by a position from before. A slot makes PostgreSQL keep changes until they are read, so drop it (for a database `shop`: `SELECT pg_drop_replication_slot('talonsearch_shop')`) if you stop using it. On MySQL and MariaDB it is `binlog_format = ROW`, `binlog_row_image = FULL`, and `REPLICATION SLAVE` and `REPLICATION CLIENT` rights. The ID of a followed table cannot be a `BINARY(n)` column. With neither, set `every`.

**TLS:** a connection is encrypted when the server offers it, and its certificate is checked. Over a network, put `?sslmode=require` at the end of the `url`: it refuses a server that does not offer TLS, which a machine in between can pretend. `sslrootcert=/path/to/ca.pem` names your own certificate authority, which is then the only one that counts. It does not make TLS a must, so set both. Without TLS, a PostgreSQL server on another computer that asks for the password as plain text does not get it, unless the `url` says `sslmode=disable`. That is for a network that encrypts everything by itself, such as Tailscale or WireGuard, where TLS is not needed. A proxy on this computer counts as this computer, so use `sslmode=require` when it passes the connection on over an open network. `sslmode=no-verify` accepts any certificate, for a server on the same computer.

A database can write a commit to its log before others see it, for as long as it waits for a standby. `serve` then waits too before it reads a table, and says so after five seconds, or it would miss the change. The same goes for each document that `follow` reads again. PostgreSQL does not tell which transactions are being committed, so with `synchronous_standby_names` set, this waits for every open transaction that writes. It cannot see a `COMMIT PREPARED` that waits for a standby just while a table is read again: after such a moment, stop `serve`, run `talonsearch sync` and start it again. MySQL tells only with `gtid_mode = ON`; without it, `serve` counts the commits that wait for a standby and allows one more second, and refuses `follow`.

An async replica, and a MySQL or Percona Galera node, has the changes of other servers in its binlog only with `log_slave_updates = ON`. Without it, `check` and `serve` refuse to follow that server, as it would miss them. MariaDB Galera with `log_bin = ON` already writes Galera-replicated writesets to its local binlog regardless of `log_slave_updates`, so MariaDB Galera nodes that are not also async replicas can be followed without enabling `log_slave_updates`.

`TRUNCATE` empties the index of a followed table. When `follow` names the table, everything is compared instead. When a table is dropped and made again, or another one is renamed to its name, `serve` reads it again. On MySQL and MariaDB it does so at once, also when a partition is emptied, dropped or exchanged. PostgreSQL does not send that a table was replaced, so there it happens within a minute, or when `serve` starts. `table` and `follow` can name a partitioned table as a whole, for which `serve` makes the publication with `publish_via_partition_root`, or one partition, for which it must be off; with a publication that you made, `serve` checks that when it starts and once a minute, and that it leaves out no kind of change and no rows. If something is wrong, it stops with the statement to run, and reads all tables of the slot again after that. It cannot notice a publication that left something out for less than a minute, or while `serve` was stopped: run `talonsearch sync` then. To follow both, give the partition its own `publication` and `slot`. With it on, PostgreSQL says nothing at all about a partition that is attached, emptied, detached or dropped: stop `serve`, run `talonsearch sync`, and start it again.

With `follow`, two kinds of changes are found only when everything is compared: those in a table that it does not name, and those that a foreign key makes by itself (`ON DELETE CASCADE`), of which MariaDB, and MySQL before 9.6, do not tell. Single changes do not wait for the comparison. The database must be able to look up one ID in the query or view. Subqueries for each field, and tables joined directly with `GROUP BY`, do that. `LIMIT` and window functions often read everything each time, which `check` tells you. The ID must be a plain column, not one put together, such as `CONCAT('post-', ID)`. For PostgreSQL, a followed table whose primary key does not have the named column needs `REPLICA IDENTITY FULL`, and so does each of its partitions.

`serve` stops at an XA transaction of MySQL or MariaDB that changes a followed table, and says how to go on. Other XA transactions do not matter.

When the columns of a followed MySQL or MariaDB table change, `serve` notices a row that no longer fits them and reads the tables of its group again. It cannot notice every change, such as one column in the place of another of the same type, and `ALTER TABLE` does not send the rows it changes. So when you replace, rename or move a column that is indexed: stop `serve`, change the table, delete the `.mysql-*.checkpoint` files in `data_dir`, and start `serve`, which then reads the tables again.

`serve` refuses HTTP writes to an index that has a `source` by default, because the database would overwrite them. For a timed source (`every`, or `query` without `follow`), set `"allow_writes": true` on the source to accept real-time HTTP document writes (`POST`/`PATCH`/`DELETE /documents`) alongside periodic full reconciliation; concurrent HTTP writes are preserved across an in-progress timer sync. While the database is unreachable, `serve` keeps answering from its last copy, retries at least every 30 seconds, and lists the index under `stale` in `GET /health`. It exits only when waiting cannot help, such as a missing table, or when an index has never held its whole table, which `serve` or `talonsearch sync` must have read once; run it under a supervisor that restarts it. Until an index has once held everything its source has, searches of it over HTTP get `503` with the code `index_filling`; that also goes for the time after the config names another table, query, database, login or server address. A timed source that fails partway changes nothing and tries again. One that comes without rows empties an index that has once held all of it; only `talonsearch sync` asks for `--allow-empty` then. (An index's first fill, and a round that changes more than 512 MB of documents, write as they read.) Database sessions that read a source are read-only.

## Following without a server

With `"http": "none"` and no `http_unix`, `talonsearch serve` listens nowhere and only keeps the indexes equal to their sources. Use it when your program opens them itself, read-only ([below](#opening-an-index-from-the-file-in-your-process)).

- `READY` means that every index with a `source` has been filled with all of it since the index was made, and that its database was reached. So start what searches after that line. It does not mean that nothing is on its way: after a restart, what changed in the meantime follows within moments, and a database can go away again, before `READY` or after it.
- At the first start too it waits for a database that it cannot reach. It still exits when waiting cannot help, such as a wrong password or a missing table. After `READY`, a source with a timer keeps its last copy at any error and tries again in its next round.
- It leaves an index without a `source` alone, and another process may write to it.
- There is no `GET /health`. The log says when the database is lost and followed again, and `talonsearch serve` publishes live process-session writer health (`filling`, `ready`, or `stale`), `heartbeat_ms`, `last_sync_ms`, and `source_lsn` into `state.shm` so co-located `openReadOnlyLive` readers can check staleness via `stats().writer_health` without HTTP or sockets. On restart, `last_sync_ms` and `source_lsn` start at `0` (and `state` starts in `filling` or `stale`) until the live writer verifies its stream or completes a sync; unresolved followed-query comparison failures stay `stale` across restarts until reconciliation succeeds.

## Opening an index from the file in your process

| Language   | Call                                                         |
| ---------- | ------------------------------------------------------------ |
| TypeScript | `TalonNativeIndex.fromConfig("products")`                    |
| Python     | `TalonNativeIndex.from_config("products")`                   |
| PHP        | `TalonNativeIndex::fromConfig('products')`                   |
| Go         | `talonsearch.OpenFromConfig("products", "talonsearch.json")` |

One process writes to an index at a time. Beside a running `serve`, open it read-only (`readOnly: true`, `read_only=True`, or Go's `OpenReadOnlyFromConfig`).

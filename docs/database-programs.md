# Separate programs that follow a database

Most setups do not need these: [`talonsearch serve`](config.md) follows a database by itself.

## PostgreSQL (`talonsearch-pg-cdc`)

`talonsearch serve` with a `source` is the simpler way to do this. Use the separate program when replication runs in its own process or needs a pre-created or failover slot.

`talonsearch-pg-cdc` speaks PostgreSQL v3 logical replication (`pgoutput` v1, `SCRAM-SHA-256`, `rustls` TLS) with zero database driver dependencies, per-transaction batching, and `UnchangedToast` preservation.

Prerequisites: `wal_level = logical`, a `REPLICATION` role with `SELECT` on the mapped table(s), `CREATE PUBLICATION <pub> FOR TABLE <schema.table>`, and a primary key unique per target index (integers, or any text type on an index with `"id_type": "string"`; `TRUNCATE` empties the index, unless other tables share it; unparseable `tenant_id`/`year` columns and unrecoverable `UnchangedToast` columns fail loudly). When another table takes the name of a mapped one while the program runs, it stops at the first change of that table and says what to do. It cannot tell when that happened while it was off: its saved position does not say which table the index was made from, so the index can keep old rows and lack new ones. After replacing a table while the program was off, delete its index and checkpoint and start with `--backfill`, or use `talonsearch serve`, which notices it at its start.

`--sslmode require` enforces TLS certificate verification via `rustls` (pass `--sslrootcert <ca.pem>` for custom CAs or `--sslmode no-verify` for self-signed dev servers). Worker threads default to `min(vCPUs, 2)` to keep memory low; pass `--threads N` to scale backfill faster. To serve a CDC-owned index over HTTP, run `talonsearchd --read-only-live` or use `openReadOnlyLive` in-process.

`talonsearch serve` also needs the right to run `pg_control_system()`, `pg_walfile_name(pg_lsn)` and `pg_current_wal_insert_lsn()` in the database it reads, to tell whether a connection reached the right server. Every role has it by default. Where it was taken away, a superuser gives it with `GRANT EXECUTE ON FUNCTION pg_control_system() TO <role>`, and so on. The separate program does not need it.

Example `mapping.json` (single object or array; leave out every `*_col` to use the `fields` and `stored` of `index_schema` instead; optional per-table `index_dir`, `index_schema`, `backfill_where`, `soft_delete_col`/`soft_delete_value`):

```json
{
  "schema": "public",
  "table": "articles",
  "id_col": "id",
  "title_col": "title",
  "code_col": "slug",
  "body_col": "body",
  "tenant_id_col": "tenant_id",
  "category_col": "category",
  "status_col": "status",
  "year_col": "year"
}
```

```bash
./target/release/talonsearch-pg-cdc \
  --url "$DATABASE_URL" \
  --sslmode require --sslrootcert /etc/ssl/certs/rds-ca.pem \
  --slot talon_slot --publication talon_pub \
  --create-slot --backfill --compact-every 1000 \
  --index-dir ./data --mapping ./mapping.json
```

## MySQL and MariaDB (`talonsearch-mysql-cdc`)

Like the PostgreSQL program above, this is what `talonsearch serve` does for you, as a separate process with the same `mapping.json`.

The program stops with an error that says what to do when a mapped table is replaced by a `RENAME`, is dropped and made again, or has a partition emptied, dropped or exchanged, and at an XA transaction that changes one.

The ID cannot be a `BINARY(n)` column: the binlog leaves out zero bytes at the end of a value and a query does not, so a delete could miss its row. The program refuses such a table; `VARBINARY` and text work.

`talonsearch-mysql-cdc` streams MySQL 5.7/8.x and MariaDB 10.x/11.x row-based binlogs (`binlog_format = ROW`, `binlog_row_image = FULL`) in pure Rust with `mysql_native_password` + `caching_sha2_password` auth, `rustls` TLS, automatic `INFORMATION_SCHEMA` column and `ENUM` label introspection, consistent-snapshot `--backfill`, per-table `index_dir` isolation, soft-delete rules, bounded reconnect backoff, `min(vCPUs, 2)` default threads, and WAL-synced `binlog.checkpoint` resume (`MYSQL_URL` and `MYSQL_*` env vars supported):

```bash
./target/release/talonsearch-mysql-cdc \
  --url "mysql://cdc_user:secret@127.0.0.1:3306/app?sslmode=prefer" \
  --backfill --compact-every 1000 \
  --index-dir ./data --mapping ./mapping.json
```

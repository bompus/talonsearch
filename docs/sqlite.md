# TalonSearch inside SQLite

`libtalonsearch_sqlite.{so,dylib,dll}` embeds TalonSearch directly inside SQLite (`sqlite3`, Python `sqlite3`, `bun:sqlite`) with zero runtime dependencies. Supports FTS5-style `WHERE <table> MATCH '...'`, `score`, lazy `snippet` and `highlighted_title`, pushed-down Roaring filters (`tenant_id`, `category`, `status`, `year`, `filter` JSON, `sort_by`), `rowid` point lookups, two-phase transactional `INSERT`/`UPDATE`/`DELETE`, relational `JOIN`s, `talonsearch_version()`, and `mode='ro_live'` `state.shm` sync alongside a writer:

It works on any index with integer IDs. An index that maps its own field names, that has fields in `filters`, or that has fields with [HTML](fields.md#fields-that-hold-html), is read-only here and shows the engine's names. SQL cannot filter by the fields in `filters` yet, and a query that does so is an error.

```sql
.load ./target/release/libtalonsearch_sqlite
CREATE VIRTUAL TABLE docs USING talonsearch(path='./data/articles', stemmer='english');
INSERT INTO docs(rowid, tenant_id, category, status, year, code, title, body)
  VALUES (1, 7, 'law', 'active', 2026, 'LAW-1', 'Paid Family Leave', 'Employees qualify for paid family leave.');
SELECT rowid, score, highlighted_title, snippet FROM docs WHERE docs MATCH 'family leave' AND tenant_id = 7 LIMIT 10;
```

A statement reads the table as it was when it began. Writes before its last row, by this connection or another process, do not add, repeat or skip a row. A join, or `IN` on a column, can read the table more than once, each time as it is then.

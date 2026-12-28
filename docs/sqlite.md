# TalonSearch inside SQLite

`libtalonsearch_sqlite.{so,dylib,dll}` embeds TalonSearch directly inside SQLite (`sqlite3`, Python `sqlite3`, `bun:sqlite`) with zero runtime dependencies. Supports FTS5-style `WHERE <table> MATCH '...'`, `score`, lazy `snippet` and `highlighted_title`, pushed-down Roaring filters (`tenant_id`, `category`, `status`, `year`, `filter` JSON, `sort_by`), `rowid` point lookups, two-phase transactional `INSERT`/`UPDATE`/`DELETE`, relational `JOIN`s, `talonsearch_version()`, and `mode='ro_live'` `state.shm` sync alongside a writer:

It works on any index with integer IDs. An index that maps its own field names, or that has fields with [HTML](fields.md#fields-that-hold-html), is read-only here and shows the engine's names.

```sql
.load ./target/release/libtalonsearch_sqlite
CREATE VIRTUAL TABLE docs USING talonsearch(path='./data/articles', stemmer='english');
INSERT INTO docs(rowid, tenant_id, category, status, year, code, title, body)
  VALUES (1, 7, 'law', 'active', 2026, 'LAW-1', 'Paid Family Leave', 'Employees qualify for paid family leave.');
SELECT rowid, score, highlighted_title, snippet FROM docs WHERE docs MATCH 'family leave' AND tenant_id = 7 LIMIT 10;
```

A search is stopped with an error [after 2 seconds](searching.md#limits) without a row. `search_timeout_ms='5000'` beside `path` changes that for the table, and `'0'` sets no limit. The rows after the first few hundred are found in further searches with the same limit each.

A statement reads the table as it was when it began. Writes before its last row, by this connection or another process, do not add, repeat or skip a row. A join, or `IN` on a column, can read the table more than once, each time as it is then.

Inside a transaction, `WHERE rowid = 42` gives the row as the transaction has it so far. A search, or a condition without a `rowid`, finds what was there before it, until `COMMIT`.

`COMMIT` writes to the index first and then to the file of the database. If the index cannot be written, for example because the disk is full, `COMMIT` fails and changes nothing. If the database cannot be written after that, `ROLLBACK` puts the index back as it was. Until then, other programs can find the new rows. They stay if the program or the computer stops in between, or if the index cannot be written again. A transaction with more than 262,143 new or changed rows writes its deletes after them.

Numbers that a query gives to `IN` on a text column are compared as texts: `category IN (SELECT n FROM allowed)` finds `'1'` for 1, but not `'01'`, which an ordinary table finds too. With a `LIMIT`, so are those in `category = (SELECT ...)` and `status = (SELECT ...)`. With a `+` before the column, SQLite compares by its own rules and reads every row that the other conditions find: `+category IN (SELECT n FROM allowed)`.

## Columns for your own fields

**A column is a plain SQL value.** Every query gives what SQLite gives for the values that the columns show, and the index only makes it faster. The one exception is `IN` with numbers from a query on a text, as above. What only the engine can do goes through the columns `filter` and `sort_by`.

An index with fields in `filters` has a column for each:

```sql
CREATE VIRTUAL TABLE goods USING talonsearch(path='./data/goods', filters='{"price": "number", "brand": "text", "made_at": "date"}');
INSERT INTO goods(rowid, title, price, brand, made_at) VALUES
  (1, 'Blue mug', 12.5, 'Acme', '2026-03-01'),
  (2, 'Red mug', 9, '["Acme","Zed"]', '2026-03-01T09:30:00+01:00');
SELECT rowid, title FROM goods WHERE goods MATCH 'mug' AND price < 20 AND brand = 'Acme';                    -- 1
SELECT rowid, title FROM goods WHERE goods MATCH 'mug' AND filter = '{"brand": "Acme"}' AND sort_by = 'price'; -- 2, 1
```

- **Several values.** A JSON list in a column is several values. The column shows them as a text, in order and each once: `["Acme","Zed"]`. So `brand = 'Acme'` finds the rows that have only this brand. `filter = '{"brand": "Acme"}'` also finds it among others.
- **Dates** show in UTC and in one form, `2026-03-01T08:30:00.000Z`, and SQL compares them as text. Compare them with this form, which is that of `toISOString()` in JavaScript, or with its beginning: `made_at >= '2026-03-01' AND made_at < '2026-04-01'`. For a whole day, or a time with an offset, use `filter`: `{"made_at": "2026-03-01"}`.
- **Order.** `ORDER BY` one number, date or boolean with a `LIMIT` takes the order from the index, which is much faster, if no document has several values in that field and the index looks up all conditions. It needs SQLite 3.38. Otherwise, for a text and for more than one column, SQLite reads every row that matches first. `sort_by = '-price,id'` always takes the order from the index. Rows without a price then come last.
- **Speed.** The index looks up `=`, `IN`, `<`, `<=`, `BETWEEN` and `IS NULL`. It looks up `>` and `>=` without an upper end only when no document has several values in that field, because a text such as `[5,8]` is greater than every number in SQL. Otherwise add an upper end, or use `filter`: `{"price": {"min": 10}}`.
- **`UPDATE`** changes the columns that it names. The others stay as they were sent.
- **Names.** SQLite does not tell capitals apart. A field whose name is taken, such as `Title`, `score` or `rowid`, has no column, and the table is then read-only.

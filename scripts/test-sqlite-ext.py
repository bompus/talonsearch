#!/usr/bin/env python3
"""End-to-end verification for the loadable TalonSearch SQLite virtual-table extension."""

from __future__ import annotations

import json
import os
import platform
import sqlite3
import sys
import tempfile
from pathlib import Path


def resolve_lib() -> Path:
    env = os.environ.get("TALONSEARCH_SQLITE_LIB")
    if env:
        return Path(env)
    root = Path(__file__).resolve().parent.parent
    sys_name = platform.system()
    if sys_name == "Darwin":
        fname = "libtalonsearch_sqlite.dylib"
    elif sys_name == "Windows":
        fname = "talonsearch_sqlite.dll"
    else:
        fname = "libtalonsearch_sqlite.so"
    return root / "target" / "release" / fname


def main() -> int:
    lib = resolve_lib()
    if not lib.is_file():
        print(f"ERROR: SQLite extension not found at {lib}", file=sys.stderr)
        return 1

    with tempfile.TemporaryDirectory(prefix="talon_sqlite_test_") as tmp:
        idx = os.path.join(tmp, "idx")
        con = sqlite3.connect(":memory:", isolation_level=None)
        con.enable_load_extension(True)
        con.load_extension(str(lib))

        ver = con.execute("SELECT talonsearch_version()").fetchone()[0]
        assert isinstance(ver, str) and "+" in ver, f"unexpected version: {ver!r}"

        con.execute(
            f"CREATE VIRTUAL TABLE docs USING talonsearch(path='{idx}', stemmer='english')"
        )
        con.execute(
            "INSERT INTO docs(rowid, tenant_id, category, status, year, code, title, body) "
            "VALUES (1, 10, 'policy', 'active', 2026, 'HR-1', 'Paid Family Leave', "
            "'Employees receive paid family and medical leave benefits.')"
        )
        con.execute(
            "INSERT INTO docs(rowid, tenant_id, category, status, year, code, title, body) "
            "VALUES (2, 10, 'policy', 'draft', 2025, 'HR-2', 'Overtime Rules', "
            "'Overtime pay applies beyond 40 hours per workweek.')"
        )
        con.execute(
            "INSERT INTO docs(rowid, tenant_id, category, status, year, code, title, body) "
            "VALUES (3, 20, 'guide', 'active', 2026, 'HR-3', 'Remote Worktree Guide', "
            "'Use git worktrees for isolated feature development.')"
        )

        # Transaction ROLLBACK must discard buffered writes.
        con.execute("BEGIN")
        con.execute(
            "INSERT INTO docs(rowid, tenant_id, category, status, year, code, title, body) "
            "VALUES (99, 10, 'policy', 'active', 2026, 'HR-99', 'Rolled Back Doc', 'Never persists')"
        )
        con.execute("ROLLBACK")
        assert con.execute("SELECT rowid FROM docs WHERE docs MATCH 'rolled'").fetchall() == []

        # Multi-term MATCH + BM25F score + highlighted snippet.
        rows = con.execute(
            "SELECT rowid, score, title, snippet, highlighted_title FROM docs WHERE docs MATCH 'family leave'"
        ).fetchall()
        assert len(rows) == 1 and rows[0][0] == 1 and rows[0][1] > 0.0
        assert "<mark>family</mark>" in rows[0][3] and "<mark>leave</mark>" in rows[0][3]

        assert rows[0][4].replace("<mark>", "").replace("</mark>", "") == rows[0][2], rows
        assert "<mark>" in rows[0][4], rows
        assert con.execute(
            "SELECT highlighted_title, snippet FROM docs WHERE docs MATCH '*' AND rowid = 1"
        ).fetchall() == [(None, None)]

        # Prefix query snippet + multi-term infix AND/OR.
        prows = con.execute(
            "SELECT rowid, snippet FROM docs WHERE docs MATCH 'worktr*'"
        ).fetchall()
        assert len(prows) == 1 and prows[0][0] == 3 and "<mark>worktrees</mark>" in prows[0][1]

        ior = con.execute("SELECT rowid FROM docs WHERE docs MATCH '*fami*|*overt*'").fetchall()
        assert sorted(r[0] for r in ior) == [1, 2], f"expected [1, 2], got {ior}"
        iand = con.execute("SELECT rowid FROM docs WHERE docs MATCH '*fami* *leav*'").fetchall()
        assert iand == [(1,)], f"expected [(1,)], got {iand}"

        # Pushed-down Roaring filters + JSON filter combined with column predicate + custom sort.
        frows = con.execute(
            "SELECT rowid FROM docs WHERE docs MATCH '*' AND tenant_id = 10 AND status = 'active'"
        ).fetchall()
        assert frows == [(1,)]

        jrows = con.execute(
            "SELECT rowid FROM docs WHERE query = '*' AND filter = '{\"exclude_statuses\":[\"draft\"]}' "
            "AND sort_by = 'id_desc'"
        ).fetchall()
        assert jrows == [(3,), (1,)]

        crows = con.execute(
            "SELECT rowid FROM docs WHERE query = '*' AND tenant_id = 10 "
            "AND filter = '{\"exclude_statuses\":[\"draft\"]}'"
        ).fetchall()
        assert crows == [(1,)], f"expected column filter preserved with JSON filter, got {crows}"

        try:
            con.execute("SELECT rowid FROM docs WHERE docs MATCH ?", ['"' + "family " * 257 + '"'])
            raise AssertionError("a phrase of 257 words was not refused")
        except sqlite3.OperationalError as e:
            assert "the most is 256" in str(e), e

        # A negative LIMIT means no limit, and a LIMIT of 0 means no rows.
        every = "SELECT rowid FROM docs WHERE docs MATCH 'family | overtime | worktrees'"
        rows = con.execute(every).fetchall()
        assert len(rows) >= 2, rows
        for limit, want in (
            ("-1", rows),
            ("-1 OFFSET 1", rows[1:]),
            ("0", []),
            ("1 OFFSET 1", rows[1:2]),
        ):
            got = con.execute(f"{every} LIMIT {limit}").fetchall()
            assert got == want, f"LIMIT {limit}: expected {want}, got {got}"

        # Standard SQL JOIN against a relational SQLite table.
        con.execute("CREATE TABLE owners(doc_id INTEGER PRIMARY KEY, owner TEXT)")
        con.execute("INSERT INTO owners VALUES (1, 'Alice'), (3, 'Bob')")
        j_sql = con.execute(
            "SELECT o.owner, d.title FROM docs d JOIN owners o ON o.doc_id = d.rowid "
            "WHERE d.docs MATCH 'family'"
        ).fetchall()
        assert j_sql == [("Alice", "Paid Family Leave")]

        # Point lookup, UPDATE, and DELETE.
        assert con.execute("SELECT rowid, code FROM docs WHERE rowid = 2").fetchall() == [
            (2, "HR-2")
        ]
        con.execute("UPDATE docs SET status = 'archived', title = 'Updated Overtime' WHERE rowid = 2")
        assert con.execute("SELECT status, title FROM docs WHERE rowid = 2").fetchall() == [
            ("archived", "Updated Overtime")
        ]
        con.execute("DELETE FROM docs WHERE rowid = 2")
        assert con.execute("SELECT rowid FROM docs WHERE rowid = 2").fetchall() == []

        # Second connection in read-only live mode sees writes via state.shm and rejects mutations.
        con2 = sqlite3.connect(":memory:", isolation_level=None)
        con2.enable_load_extension(True)
        con2.load_extension(str(lib))
        con2.execute(
            f"CREATE VIRTUAL TABLE docs_ro USING talonsearch(path='{idx}', mode='ro_live')"
        )
        assert con2.execute("SELECT rowid FROM docs_ro WHERE docs_ro MATCH 'shm'").fetchall() == []

        # A write after the search, before the columns are read, must not change the row: it keeps
        # the version that matched. `edit` runs between the two.
        def edit(sql):
            con.execute(sql)
            return 1

        con2.create_function("edit", 1, edit)
        old = ("Race one", "shared raceword body", 41)
        for where in ("", " AND rowid = 900", " AND rowid = 900 AND tenant_id = 41"):
            for change in (
                "UPDATE docs SET title = 'Changed', body = 'other text' WHERE rowid = 900",
                "UPDATE docs SET tenant_id = 42 WHERE rowid = 900",
                "DELETE FROM docs WHERE rowid = 900",
            ):
                con.execute("DELETE FROM docs WHERE rowid = 900")
                con.execute(
                    "INSERT INTO docs(rowid, title, body, tenant_id) VALUES (900, ?, ?, ?)", old
                )
                row = con2.execute(
                    "SELECT edit(?), title, body, tenant_id FROM docs_ro "
                    f"WHERE docs_ro MATCH 'raceword'{where}",
                    [change],
                ).fetchall()
                assert row == [(1, *old)], f"{where or 'no row ID'}, {change}: {row}"
        con.execute("DELETE FROM docs WHERE rowid = 900")

        con.execute(
            "INSERT INTO docs(rowid, tenant_id, category, status, year, code, title, body) "
            "VALUES (4, 10, 'policy', 'active', 2026, 'HR-4', 'Live Sync Doc', 'Visible via shm')"
        )
        assert con2.execute(
            "SELECT rowid, title FROM docs_ro WHERE docs_ro MATCH 'shm'"
        ).fetchall() == [(4, "Live Sync Doc")]

        try:
            con2.execute(
                "INSERT INTO docs_ro(rowid, title, body) VALUES (5, 'Nope', 'Readonly')"
            )
            raise AssertionError("expected SQLITE_READONLY on ro_live virtual table")
        except sqlite3.OperationalError:
            pass

        # Multi-row INSERT inside BEGIN + explicit SAVEPOINT / ROLLBACK TO / RELEASE (xSavepoint ABI).
        con.execute("BEGIN")
        con.execute(
            "INSERT INTO docs(rowid, tenant_id, category, status, year, code, title, body) VALUES "
            "(10, 0, 'policy', 'active', 2024, 'HR-10', 'Alpha Title', 'Body mentions zebra'), "
            "(11, 10, 'policy', 'active', 2027, 'HR-11', 'Beta Title', 'Body mentions family')"
        )
        con.execute("SAVEPOINT sp1")
        con.execute(
            "INSERT INTO docs(rowid, tenant_id, category, status, year, code, title, body) "
            "VALUES (12, 10, 'policy', 'active', 2028, 'HR-12', 'Rolled Savepoint', 'Should vanish')"
        )
        con.execute("ROLLBACK TO sp1")
        con.execute("RELEASE sp1")
        con.execute("COMMIT")
        assert con.execute("SELECT rowid FROM docs WHERE rowid = 10").fetchall() == [(10,)]
        assert con.execute("SELECT rowid FROM docs WHERE rowid = 11").fetchall() == [(11,)]
        assert con.execute("SELECT rowid FROM docs WHERE rowid = 12").fetchall() == []

        # Rowid + filter ACL enforcement & MATCH + rowid intersection.
        assert con.execute("SELECT rowid FROM docs WHERE rowid = 1 AND tenant_id = 10").fetchall() == [(1,)]
        assert con.execute("SELECT rowid FROM docs WHERE rowid = 1 AND tenant_id = 20").fetchall() == []
        assert con.execute("SELECT rowid FROM docs WHERE docs MATCH 'family' AND rowid = 1").fetchall() == [(1,)]
        assert con.execute("SELECT rowid FROM docs WHERE docs MATCH 'family' AND rowid = 3").fetchall() == []

        # Column-scoped MATCH (`title MATCH` must NOT match body-only hits).
        trows = con.execute("SELECT rowid FROM docs WHERE title MATCH 'zebra'").fetchall()
        assert trows == [], f"title MATCH leaked body-only doc: {trows}"
        trows2 = con.execute("SELECT rowid FROM docs WHERE title MATCH 'alpha'").fetchall()
        assert trows2 == [(10,)], f"title MATCH missed title hit: {trows2}"

        # Negative / NULL filter predicates fail closed (never match tenant 0 or all rows).
        assert con.execute("SELECT rowid FROM docs WHERE tenant_id = -1").fetchall() == []
        assert con.execute("SELECT rowid FROM docs WHERE year = -5").fetchall() == []
        for repeated, field in (
            ('{"tenant_id":10,"tenant_id":20}', "tenant_id"),
            ('{"status":"a","status":"b"}', "status"),
        ):
            try:
                rows = con.execute("SELECT rowid FROM docs WHERE filter = ?", (repeated,)).fetchall()
                raise AssertionError(f"a repeated {field} in `filter` returned {rows}")
            except sqlite3.OperationalError as e:
                assert f"duplicate field `{field}` at line 1" in str(e), e
        for where in ("tenant_id = NULL", "tenant_id IN (NULL)", "tenant_id IS NULL", "filter = NULL"):
            for match in ("", "docs MATCH 'family' AND "):
                rows = con.execute(f"SELECT rowid FROM docs WHERE {match}{where}").fetchall()
                assert rows == [], f"{match}{where} returned {rows}"
        assert con.execute("SELECT rowid FROM docs WHERE tenant_id = ?", (None,)).fetchall() == []
        for key in ("tenant_id", "tenant_ids"):
            try:
                rows = con.execute(
                    "SELECT rowid FROM docs WHERE filter = ?", (json.dumps({key: None}),)
                ).fetchall()
                raise AssertionError(f"a null {key} in `filter` returned {rows}")
            except sqlite3.OperationalError as e:
                assert f"filter `{key}` has no value" in str(e), e
        assert con.execute("SELECT rowid FROM docs WHERE docs MATCH NULL").fetchall() == []
        assert con.execute(
            "SELECT rowid FROM docs WHERE filter = '{\"tenant_id\":10}' AND tenant_id = 20"
        ).fetchall() == []

        # ORDER BY year DESC LIMIT 1 and unconsumed ORDER BY title ASC LIMIT 1.
        newest = con.execute(
            "SELECT rowid, year FROM docs WHERE docs MATCH 'family' ORDER BY year DESC LIMIT 1"
        ).fetchall()
        assert newest == [(11, 2027)], f"ORDER BY year DESC LIMIT 1 failed: {newest}"
        by_title = con.execute(
            "SELECT rowid FROM docs WHERE docs MATCH 'family' ORDER BY title ASC LIMIT 1"
        ).fetchall()
        assert by_title == [(11,)], f"unconsumed ORDER BY title ASC LIMIT 1 failed: {by_title}"

        # Unclamped pagination past 1,000 rows (`SELECT count(*)` + `LIMIT 1200`).
        con.execute("BEGIN")
        for i in range(1000, 2250):
            con.execute(
                "INSERT INTO docs(rowid, tenant_id, category, status, year, code, title, body) "
                "VALUES (?, 77, 'bulk', 'active', 2026, ?, ?, 'bulkmarker token')",
                (i, f"B-{i}", f"Bulk Doc {i}"),
            )
        con.execute("COMMIT")
        cnt = con.execute(
            "SELECT count(*) FROM docs WHERE docs MATCH 'bulkmarker' AND tenant_id = 77"
        ).fetchone()[0]
        assert cnt == 1250, f"expected 1250 unclamped matches, got {cnt}"
        lim_rows = con.execute(
            "SELECT rowid FROM docs WHERE docs MATCH 'bulkmarker' AND tenant_id = 77 LIMIT 1150"
        ).fetchall()
        assert len(lim_rows) == 1150, f"expected 1150 rows with LIMIT 1150, got {len(lim_rows)}"

        # OFFSET counts the rows that the statement finds, also with conditions that SQLite checks itself.
        for where, order in (
            ("tenant_id = 77", ""),
            ("docs MATCH 'bulkmarker'", ""),
            ("docs MATCH 'bulkmarker'", " ORDER BY rowid DESC"),
            ("docs MATCH 'bulkmarker'", " ORDER BY title DESC"),
            ("docs MATCH 'bulkmarker' AND title LIKE '%7%'", ""),
            ("docs MATCH 'bulkmarker' AND rowid % 2 = 0", " ORDER BY rowid"),
            ("tenant_id IN (10, 77)", ""),
        ):
            sql = f"SELECT rowid, title FROM docs WHERE {where}{order}"
            rows = con.execute(sql).fetchall()
            for limit, offset in ((5, 0), (5, 3), (1100, 40), (-1, 300), (10, 5000)):
                got = con.execute(f"{sql} LIMIT {limit} OFFSET {offset}").fetchall()
                end = None if limit < 0 else offset + limit
                assert got == rows[offset:end], f"{sql} LIMIT {limit} OFFSET {offset}"
        assert con.execute("SELECT rowid FROM docs WHERE rowid = 1 LIMIT 1 OFFSET 1").fetchall() == []
        for far in (4_000_000_000_000, 2**63 - 1):
            for where in ("tenant_id = 77", "docs MATCH 'bulkmarker'", "docs MATCH '\"bulkmarker token\"'"):
                sql = f"SELECT rowid FROM docs WHERE {where}"
                rows = con.execute(sql).fetchall()
                assert con.execute(f"{sql} LIMIT 10 OFFSET {far}").fetchall() == []
                assert con.execute(f"{sql} LIMIT {far} OFFSET 1200").fetchall() == rows[1200:]
        # The parts of a UNION ALL share one OFFSET.
        parts = "SELECT rowid FROM docs WHERE tenant_id = 10 UNION ALL SELECT rowid FROM docs WHERE tenant_id = 77"
        rows = con.execute(parts).fetchall()
        for offset in (1, 3, 20, 700):
            got = con.execute(f"{parts} LIMIT 5 OFFSET {offset}").fetchall()
            assert got == rows[offset : offset + 5], f"UNION ALL OFFSET {offset}: {got}"

        # Writes by either connection while a statement is read change none of its rows.
        new_id = 3000
        for sql in (
            "SELECT rowid, title FROM {t} WHERE tenant_id = 77",
            "SELECT rowid, title FROM {t} WHERE tenant_id = 77 ORDER BY rowid DESC",
            "SELECT rowid, score, title FROM {t} WHERE {t} MATCH 'bulkmarker'",
            "SELECT rowid, year, title FROM {t} WHERE {t} MATCH 'bulkmarker' ORDER BY year",
        ):
            for reader, table in ((con, "docs"), (con2, "docs_ro")):
                before = reader.execute(sql.format(t=table)).fetchall()
                assert len(before) > 1200, len(before)
                cur = reader.execute(sql.format(t=table))
                rows = cur.fetchmany(10)
                last = before[-1][0]
                con.execute("UPDATE docs SET title = title || '!', year = 2030 WHERE rowid = ?", (last,))
                con.execute("DELETE FROM docs WHERE rowid = ?", (before[-2][0],))
                con.execute(
                    "INSERT INTO docs(rowid, tenant_id, title, body) VALUES (?, 77, 'New', 'bulkmarker')",
                    (new_id,),
                )
                new_id += 1
                rows += cur.fetchall()
                assert rows == before, f"{sql} on {table}"
                after = reader.execute(sql.format(t=table)).fetchall()
                assert after != before and len(after) == len(before), f"{sql} on {table}"

        # A statement that is not read to its end.
        cur = con.execute("SELECT rowid FROM docs WHERE docs MATCH 'bulkmarker'")
        assert len(cur.fetchmany(300)) == 300
        cur.close()

        con2.close()
        con.close()

        # An index that maps its own field names is read-only here: every kind of write is refused.
        sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "packages/python/src"))
        from talonsearch import TalonNativeIndex

        mapped = Path(tmp) / "mapped"
        with TalonNativeIndex.open_or_create(mapped, schema={"fields": {"title": "name"}}) as idx:
            idx.upsert({"id": 1, "name": "Mug"})
        con3 = sqlite3.connect(":memory:", isolation_level=None)
        con3.enable_load_extension(True)
        con3.load_extension(str(lib))
        con3.execute(f"CREATE VIRTUAL TABLE m USING talonsearch(path='{mapped}')")
        for sql in (
            "DELETE FROM m WHERE rowid = 1",
            "UPDATE m SET title = 'x' WHERE rowid = 1",
            "INSERT INTO m(rowid, title) VALUES (2, 'x')",
        ):
            try:
                con3.execute(sql)
            except sqlite3.Error:
                pass
            else:
                raise AssertionError(f"expected a mapped index to refuse: {sql}")
        assert con3.execute("SELECT title FROM m WHERE rowid = 1").fetchall() == [("Mug",)]
        con3.close()

    print(f"SQLite extension tests passed ({ver})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

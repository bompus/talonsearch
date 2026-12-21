#!/usr/bin/env python3
"""End-to-end verification for the loadable TalonSearch SQLite virtual-table extension."""

from __future__ import annotations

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
            f"CREATE VIRTUAL TABLE docs USING talonsearch(path='{idx}', stemmer='english', min_infix_len=2)"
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
            "SELECT rowid, score, title, snippet FROM docs WHERE docs MATCH 'family leave'"
        ).fetchall()
        assert len(rows) == 1 and rows[0][0] == 1 and rows[0][1] > 0.0
        assert "<mark>family</mark>" in rows[0][3] and "<mark>leave</mark>" in rows[0][3]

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

        con2.close()
        con.close()

    print(f"SQLite extension tests passed ({ver})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

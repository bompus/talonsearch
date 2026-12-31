#!/usr/bin/env python3
"""End-to-end verification for the loadable TalonSearch SQLite virtual-table extension."""

from __future__ import annotations

import itertools
import json
import os
import platform
import random
import sqlite3
import sys
import tempfile
from collections.abc import Callable
from pathlib import Path

# The documents of a table as a client gets them.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "packages/python/src"))
from talonsearch import TalonNativeIndex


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


def connect() -> sqlite3.Connection:
    con = sqlite3.connect(":memory:", isolation_level=None)
    con.enable_load_extension(True)
    con.load_extension(str(resolve_lib()))
    return con


def random_docs(rng: random.Random, count: int, lists: bool = True, empty: bool = True) -> dict[int, dict]:
    """Documents with own fields in every form that a client can send. `lists`: some have several values.
    `empty`: some have none."""

    def date() -> str:
        day = f"20{rng.randrange(24, 27)}-{rng.randrange(1, 13):02}-{rng.randrange(1, 4):02}"
        time = f"T{rng.randrange(3):02}:00:0{rng.randrange(2)}"
        return day + rng.choice(["", "", *(time + end for end in ("Z", ".100Z", ".250Z", "+02:00", "-01:30"))])

    makers = {
        "price": lambda: rng.choice([rng.randrange(20), rng.randrange(80) / 4, -1.5, 2**53, 2**60]),
        "brand": lambda: rng.choice(["Acme", "acme", "Ärzte", "Zed", "5", "5.0", '["Acme","Zed"]', "[", ""]),
        "made_at": date,
        "in_stock": lambda: rng.random() < 0.5,
    }

    def value(make: Callable[[], object]) -> object:
        several = [make() for _ in range(rng.randrange(4))]
        return rng.choice([make(), make(), make(), make(), *([None] * empty), *([several] * lists)])

    docs = {}
    for i in range(count):
        docs[i] = {"id": i, "title": rng.choice(["mug", "cup", "mug cup"]), "body": f"b{i}"}
        docs[i] |= {name: rng.choice(["Acme", "acme", "acme "]) for name in ("category", "status")}
        docs[i]["year"] = rng.choice([2024, 2025, 2026.5, "2025"])
        docs[i] |= {name: value(make) for name, make in makers.items() if not empty or rng.random() < 0.95}
    return docs


OWN = {"price": "number", "brand": "filter", "made_at": "date", "in_stock": "filter"}
OTHERS = {"title": "title", "body": "text", "category": "filter", "status": "filter", "year": "number"}
FIELDS = {**OTHERS, **OWN}


def check_wide_rows(con: sqlite3.Connection, tmp: str) -> None:
    names = [f"f{i}" for i in range(70)]
    fields = json.dumps({"title": "title", **dict.fromkeys(names, "keep")})
    con.execute(f"CREATE VIRTUAL TABLE wide USING talonsearch(path='{tmp}/wide', fields='{fields}')")
    con.executemany("INSERT INTO wide(rowid,f0,f69) VALUES (?,?,?)", [(1, "a", "b"), (2, "c", None)])
    for order in ["ASC", "DESC"]:
        rows = list(con.execute(f"SELECT f69,f0,f69 FROM wide ORDER BY rowid {order}"))
        want = [("b", "a", "b"), (None, "c", None)]
        assert rows == (want if order == "ASC" else want[::-1])


def check_own_fields(con: sqlite3.Connection, tmp: str) -> None:
    """Every query gives what it gives on an ordinary table that has what the columns show."""
    rng = random.Random(1)
    docs = random_docs(rng, 1500)
    with TalonNativeIndex.open_or_create(f"{tmp}/goods", schema={"fields": FIELDS}) as index:
        index.upsert(list(docs.values()))
    con.execute(f"CREATE VIRTUAL TABLE goods USING talonsearch(path='{tmp}/goods')")
    fill_plain(con)

    def seen(name: str) -> object:
        """What a row shows, or a part of a text, or its bytes."""
        shown = con.execute(f"SELECT {name} FROM plain WHERE id = ?", [rng.randrange(1500)]).fetchone()[0]
        if isinstance(shown, str):
            shown = shown[: rng.randrange(len(shown) + 1)] if rng.random() < 0.4 else shown
            return shown.encode() if rng.random() < 0.1 else shown
        return shown

    def other() -> object:
        return rng.choice(
            [None, "", "[", "soon", "cheap", "5", 5, 5.0, "7.5", 2**53 + 1, 2**62, 1e300, float("inf"), 0, 1, 2, b"5"]
            + ["2025", "2025-03", "2025-03-01T01:00", "2025-03-01T01:00:00+02:00", "2025-03-01 01:00:00"]
        )

    def value(name: str) -> object:
        return seen(name) if rng.random() < 0.8 else other()

    def condition() -> tuple[str, list[object]]:
        name, text = rng.choice(list(OWN)), rng.choice(["brand", "category", "status"])
        how = rng.choice(["=", "=", "<", ">", "<=", ">=", "!=", "IS", "IS NOT"])
        return rng.choice(
            [
                lambda: (f"{name} {how} ?", [value(name)]),
                lambda: (f"{name} {how} ?", [value(name)]),
                lambda: (f"? {how} {name}", [value(name)]),
                lambda: (f"{name} BETWEEN ? AND ?", [value(name), value(name)]),
                lambda: (f"{name} IN (?, ?, ?)", [value(name) for _ in range(3)]),
                lambda: (f"{name} IN (SELECT {name} FROM plain AS p WHERE p.id < ?)", [rng.randrange(40)]),
                lambda: (f"{name} = (SELECT {name} FROM plain AS p WHERE p.id = ?)", [rng.randrange(1500)]),
                lambda: (f"{name} {how} {rng.choice(list(OWN))}", []),
                lambda: (f"{name} COLLATE {rng.choice(['NOCASE', 'RTRIM'])} {how} ?", [value(name)]),
                lambda: (f"{text} COLLATE {rng.choice(['NOCASE', 'RTRIM', 'BINARY'])} {how} ?", ["acme"]),
                lambda: (f"{text} COLLATE NOCASE IN (?, 'zed')", ["ACME"]),
                lambda: (f"{name} IS {rng.choice(['', 'NOT '])}NULL", []),
                lambda: (rng.choice(["brand LIKE 'a%'", "in_stock", "NOT in_stock", "title = 'cup'"]), []),
            ]
        )()

    # SQLite < 3.46 passes LIMIT to xBestIndex even when a same-table comparison is omitted from aConstraint.
    same_table_sql = (
        "SELECT {id}, title, price, brand, made_at, in_stock FROM {table} "
        "WHERE {word} AND price >= in_stock ORDER BY {id} DESC LIMIT 7"
    )
    want_same = con.execute(
        same_table_sql.format(id="id", table="plain", word="title LIKE '%mug%'")
    ).fetchall()
    got_same = con.execute(
        same_table_sql.format(id="rowid", table="goods", word="goods MATCH 'mug'")
    ).fetchall()
    assert want_same and got_same == want_same, (got_same, want_same)

    found = 0
    for _ in range(3000):
        parts = [condition() for _ in range(rng.randrange(1, 4))]
        # SQLite 3.46 makes one `IN` of an `OR` and then forgets a collation, with an index of its own too.
        has_collation = any("COLLATE" in sql for sql, _ in parts)
        joined = (" AND " if has_collation else rng.choice([" AND ", " AND ", " OR "])).join(f"({sql})" for sql, _ in parts)
        args = [arg for _, args in parts for arg in args]
        by = [f"{rng.choice(list(OWN))}{rng.choice(['', ' DESC'])}" for _ in range(rng.randrange(3))]
        order = ", ".join([*by, rng.choice(["{id}", "{id} DESC"])])
        tail = rng.choice(["", " LIMIT 7", f" LIMIT 20 OFFSET {rng.randrange(50)}"])
        word = rng.random() < 0.3
        sql = f"SELECT {{id}}, * FROM {{table}} WHERE {{word}} AND ({joined}{{more}}) ORDER BY {order}{tail}"
        marks = rng.choice(["", ", {score}", ", {score}, highlighted_title, snippet" if word else ""])
        sql = sql.replace("*", "title, price, brand, made_at, in_stock" + marks, 1)
        ours = {"id": "rowid", "table": "goods", "word": "goods MATCH 'mug'" if word else "1", "score": "score"}
        theirs = {"id": "id", "table": "plain", "word": "title LIKE '%mug%'" if word else "1"}
        theirs["score"] = "score" if word else "1.0"
        want = con.execute(sql.format(**theirs, more=""), args).fetchall()
        # The second is for SQLite alone: no index can answer it.
        for more in ("", " OR length(title) = 999"):
            asked = sql.format(**ours, more=more)
            assert con.execute(asked, args).fetchall() == want, (asked, args)
        found += bool(want)
    assert found > 1000, found

    for name in OWN:
        join = "SELECT p.id, g.{id} FROM plain AS p JOIN {table} AS g ON g.%s = p.%s WHERE p.id < 30 ORDER BY 1, 2"
        ours, theirs = (join % (name, name)).format(id="rowid", table="goods"), join % (name, name)
        want = con.execute(theirs.format(id="id", table="plain")).fetchall()
        assert want and con.execute(ours).fetchall() == want, name

    def ids(where: str) -> list[int]:
        return [row[0] for row in con.execute(f"SELECT rowid FROM goods WHERE {where}")]

    # What the columns show, and what only the engine finds.
    many = {"price": [9000, 5001, 9000], "brand": ["y", "x"], "made_at": ["2031-01-02", "2031-01-01T01:00:00+01:00"]}
    with TalonNativeIndex.open_or_create(f"{tmp}/few", schema={"fields": FIELDS}) as index:
        index.upsert({"id": 1, "title": "many", "in_stock": [True, False]} | many)
        index.upsert({"id": 2, "title": "one", "price": ["8000.50"], "brand": "x", "made_at": "2031-01-01"})
        index.upsert({"id": 3, "title": "none", "price": [], "brand": "", "made_at": None})
    con.execute("DROP TABLE goods")
    con.execute(f"CREATE VIRTUAL TABLE goods USING talonsearch(path='{tmp}/few')")
    assert con.execute("SELECT price, brand, made_at, in_stock FROM goods ORDER BY rowid").fetchall() == [
        ("[5001,9000]", '["x","y"]', '["2031-01-01T00:00:00.000Z","2031-01-02T00:00:00.000Z"]', '["false","true"]'),
        (8000.5, "x", "2031-01-01T00:00:00.000Z", None),
        (None, None, None, None),
    ]
    for where, want in (
        ("brand = 'x'", [2]),
        ("""filter = '{"brand": "x"}' AND sort_by = 'id'""", [1, 2]),
        ("""filter = '{"made_at": "2031-01-01"}' AND sort_by = '-id'""", [2, 1]),
        ("""filter = '{"price": {"min": 8500}}'""", [1]),
        ("sort_by = '-price, id'", [1, 2, 3]),
        ("sort_by = 'price' AND price IS NOT NULL", [1, 2]),
        ("made_at > '2031-01-01' AND made_at < '2031-01-02'", [2]),
        ("made_at = '2031-01-01'", []),
        ("goods MATCH 'mayn'", []),
        ("goods MATCH 'mayn' AND allow_typos = 1", [1]),
        ("goods MATCH 'mayn' AND allow_typos = 0", []),
        ("goods MATCH 'mayn' AND allow_typos = NULL", []),
        ("goods MATCH 'many' AND typed_words_first = 0", [1]),
        ("goods MATCH 'many' AND typed_words_first = NULL", [1]),
    ):
        assert ids(where) == want, (where, ids(where))
    for where in ("sort_by = 'prise'", "goods MATCH 'mug' AND allow_typos = 'yess'"):
        try:
            ids(where)
        except sqlite3.Error as e:
            assert where.split("'")[-2] in str(e), e
        else:
            raise AssertionError(f"taken: {where}")
    for given, why in ((1, "make the index again"), (2, "has to be 0 or 1")):
        try:
            ids(f"goods MATCH 'many' AND typed_words_first = {given}")
        except sqlite3.Error as e:
            assert why in str(e), e
        else:
            raise AssertionError(f"taken: {given}")
    con.execute("DROP TABLE goods")
    con.execute("DROP TABLE plain")

    with TalonNativeIndex.open_or_create(f"{tmp}/typed", schema={"typed_words_first": True}) as index:
        index.upsert([{"id": 1, "title": "jumps"}, {"id": 2, "title": "jumping"}])
    con.execute(f"CREATE VIRTUAL TABLE typed USING talonsearch(path='{tmp}/typed')")
    for more, want in (("", [2, 1]), (" AND typed_words_first = 1", [2, 1]), (" AND typed_words_first = 0", [1, 2])):
        sql = f"SELECT rowid FROM typed WHERE typed MATCH 'jumping'{more} ORDER BY score DESC"
        assert [row[0] for row in con.execute(sql)] == want, (sql, want)
    con.execute("DROP TABLE typed")


PLAIN = (
    "CREATE TABLE IF NOT EXISTS plain(id INTEGER PRIMARY KEY, title TEXT, price NUMERIC, brand TEXT, made_at TEXT, "
    "in_stock TEXT, category TEXT, status TEXT, score REAL, highlighted_title TEXT, snippet TEXT)"
)
SHOWN = "title, price, brand, made_at, in_stock, category, status"


def fill_plain(con: sqlite3.Connection) -> None:
    """Makes an ordinary table of what the columns of `goods` show, with what a search by relevance says.

    A table that is there stays, because SQLite makes all its plans again when one goes."""
    con.execute(PLAIN)
    con.execute("DELETE FROM plain")
    con.execute(f"INSERT INTO plain(id, {SHOWN}) SELECT rowid, {SHOWN} FROM goods")
    found = con.execute("SELECT score, highlighted_title, snippet, rowid FROM goods WHERE goods MATCH 'mug'").fetchall()
    con.executemany("UPDATE plain SET score = ?, highlighted_title = ?, snippet = ? WHERE id = ?", found)


def check_order_and_lower_ends(con: sqlite3.Connection, tmp: str, lists: bool, empty: bool, place: str) -> None:
    """The order of one own column, and a lower end alone. The index answers them unless a document has several
    values, also one that comes after SQLite made its plan."""
    rng = random.Random(3)
    path = f"{tmp}/order-{lists}-{empty}-{place}"
    docs = list(random_docs(rng, 900, lists, empty).values())
    with TalonNativeIndex.open_or_create(path, schema={"fields": FIELDS}) as index:
        index.upsert(docs[:450])
        if place != "memory":
            index.flush()
        index.upsert(docs[450:])
        if place == "disk":
            index.flush()
    con.execute(f"CREATE VIRTUAL TABLE goods USING talonsearch(path='{path}')")
    fill_plain(con)
    columns = ["price", "made_at", "in_stock"]

    def in_order(sql: str) -> bool:
        """Whether SQLite leaves the order to the index."""
        plan = con.execute("EXPLAIN QUERY PLAN " + sql).fetchall()
        return "ORDER BY" not in str(plan)

    # Older ones do not tell the index of a `LIMIT`.
    for name in columns[:2] if sqlite3.sqlite_version_info >= (3, 38) else []:
        for way in ("", " DESC"):
            assert in_order(f"SELECT rowid FROM goods ORDER BY {name}{way} LIMIT 9") != lists, (name, way, place)
    assert not in_order("SELECT rowid FROM goods ORDER BY brand LIMIT 9")
    assert not in_order("SELECT rowid FROM goods ORDER BY in_stock LIMIT 9")
    assert not in_order("SELECT rowid FROM goods ORDER BY price")
    assert not in_order("SELECT rowid FROM goods WHERE title = 'cup' ORDER BY price LIMIT 9")
    assert not in_order("SELECT rowid FROM goods ORDER BY price NULLS LAST LIMIT 9")

    def compare(sql: str, args: list[object], by: int) -> None:
        """Rows with equal values can come in any order."""
        ours, theirs = (sql.format(id=i, table=t, word=w) for i, t, w in (
            ("rowid", "goods", "goods MATCH 'mug'"), ("id", "plain", "title LIKE '%mug%'")))
        got, want = con.execute(ours, args).fetchall(), con.execute(theirs, args).fetchall()
        assert [row[by] for row in got] == [row[by] for row in want], (ours, args, place)
        every = con.execute(theirs.split(" LIMIT ")[0], args).fetchall()
        assert len(set(got)) == len(got) and set(got) <= set(every), (ours, args, place)

    asked = []
    for _ in range(120):
        name, other = rng.choice(columns), rng.choice(columns)
        seen = [con.execute(f"SELECT {other} FROM plain WHERE id = ?", [rng.randrange(900)]).fetchone()[0] for _ in "ab"]
        where, args = rng.choice([
            ("", []),
            ("", []),
            (f"{other} > ?", seen[:1]),
            (f"{other} >= ?", seen[:1]),
            (f"? < {other}", seen[:1]),
            (f"{other} > ? AND {name} IS NOT NULL", seen[:1]),
            (f"{other} IN (?, ?)", seen),
            (f"{other} <= ? AND brand > 'B'", seen[:1]),
            (f"{name} IS NULL", []),
        ])
        # SQLite tells the index of a `LIMIT` only without conditions such as `1`.
        parts = [part for part in (rng.choice(["", "", "{word}"]), where) if part]
        everything = "WHERE " + " AND ".join(parts) if parts else ""
        way = rng.choice(["", " ASC", " DESC", " DESC", " NULLS LAST", " DESC NULLS FIRST"])
        tail = rng.choice(["", " LIMIT 7", " LIMIT 300", f" LIMIT 20 OFFSET {rng.randrange(400)}"])
        marks = ", score, highlighted_title, snippet" if "{word}" in parts and rng.random() < 0.5 else ""
        sql = f"SELECT {{id}}, {SHOWN}{marks} FROM {{table}} {everything} ORDER BY {name}{way}{tail}"
        asked.append((sql, args, 2 + ["price", "brand", "made_at", "in_stock"].index(name)))
        compare(*asked[-1])
        where = where or "1"
        want = f"SELECT {name}, count(*) FROM {{}} WHERE {where} GROUP BY {name}"
        assert con.execute(want.format("goods"), args).fetchall() == con.execute(want.format("plain"), args).fetchall()
        want = f"SELECT DISTINCT {name} FROM {{}} WHERE {where}"
        assert set(con.execute(want.format("goods"), args)) == set(con.execute(want.format("plain"), args)), want
    # Statements that SQLite has made its plan for, before each of these rows is there.
    late = [query for query in asked if "LIMIT" in query[0]][:16]
    # The first list is the first row of this one.
    late.append((f"SELECT {{id}}, {SHOWN} FROM {{table}} ORDER BY price DESC LIMIT 3", [], 2))
    for i, row in enumerate(([None] * 4, ["[3,1]", "[1]", '["2025-01-01","2027-01-01"]', "[true,false]"], [2, "Zed", None, 1])):
        for sql, args, by in late:
            compare(sql, args, by)
        con.execute(f"INSERT INTO goods(rowid, {SHOWN}) VALUES (?, 'mug', ?, ?, ?, ?, 'Acme', 'Acme')", [2000 + i, *row])
        fill_plain(con)
        for sql, args, by in late:
            compare(sql, args, by)
    con.execute("DROP TABLE goods")
    con.execute("DROP TABLE plain")


def check_marks(con: sqlite3.Connection, tmp: str) -> None:
    """The score and the marks of a hit are the same in every order, also on later pages."""
    path = f"{tmp}/marks"
    with TalonNativeIndex.open_or_create(path, schema={"fields": FIELDS}) as index:
        docs = [{"id": i, "title": "mug " * (i % 3 + 1), "body": "cup " * (i % 7), "year": i % 9, "price": i % 50} for i in range(1500)]
        index.upsert(docs[:900])
        index.flush()
        index.upsert(docs[900:])
    con.execute(f"CREATE VIRTUAL TABLE marks USING talonsearch(path='{path}')")
    for query in ("mug", "mug cup", '"mug mug"', "mu*", "mug -cup", "*"):
        rows = "SELECT rowid, score, highlighted_title, snippet FROM marks WHERE marks MATCH ?"
        want = {row[0]: row for row in con.execute(rows, [query])}
        assert len(want) > 200 and (query == "*" or len({row[1] for row in want.values()}) > 1), query
        orders = [f" ORDER BY {name}{way}{tail}" for name in ("price", "year", "rowid") for way in ("", " DESC") for tail in ("", " LIMIT 900")]
        orders += [f" AND sort_by = '{by}'" for by in ("price", "-price,id", "id", "-id", "-year", "relevance")]
        for order in orders:
            got = con.execute(rows + order, [query]).fetchall()
            assert len(got) == min(len(want), 900 if "LIMIT" in order else 1500), (query, order)
            for row in got:
                assert row == want[row[0]], (query, order, row, want[row[0]])
        for order in ("", " ORDER BY price", " ORDER BY year LIMIT 5", " ORDER BY rowid", " AND sort_by = '-year'"):
            one = max(want)
            assert con.execute(f"{rows} AND rowid = {one}{order}", [query]).fetchall() == [want[one]], (query, order)
    con.execute("DROP TABLE marks")


def check_quotes(con: sqlite3.Connection, tmp: str) -> None:
    """In a quoted argument, two of its quotes are one."""
    path = f"{tmp}/it's 5\" wide"
    names = {"seller's price": "number", 'size "inch"': "number"}
    price, size = ('"' + name.replace('"', '""') + '"' for name in names)
    columns = f"{price}, {size}"
    for quote in ("'", '"'):
        quoted = [quote + text.replace(quote, quote * 2) + quote for text in (path, json.dumps({"title": "title"} | names))]
        for _ in range(2):
            con.execute(f"CREATE VIRTUAL TABLE quoted USING talonsearch(path={quoted[0]}, fields={quoted[1]})")
            con.execute(f"INSERT INTO quoted(rowid, title, {columns}) VALUES (1, 'mug', 5, 7)")
            row = con.execute(f"SELECT {columns} FROM quoted WHERE {price} = 5").fetchall()
            assert row == [(5, 7)], row
            con.execute("DROP TABLE quoted")
    assert Path(path).is_dir()


def check_taken_names(con: sqlite3.Connection, tmp: str) -> None:
    """A field whose name is taken has no column, and a write would lose its values."""
    for name in ("Score", "RowId", "_rowid_", "oid", "taken"):
        path = f"{tmp}/taken-{name}"
        with TalonNativeIndex.open_or_create(path, schema={"fields": {"title": "title", name: "number"}}) as index:
            index.upsert({"id": 1, "title": "mug", name: 77})
        con.execute(f"CREATE VIRTUAL TABLE taken USING talonsearch(path='{path}')")
        assert con.execute("SELECT rowid, oid, title FROM taken WHERE rowid = 1").fetchall() == [(1, 1, "mug")]
        for sql in ("INSERT INTO taken(rowid, title) VALUES (2, 'cup')", "DELETE FROM taken WHERE rowid = 1"):
            try:
                con.execute(sql)
            except sqlite3.Error as e:
                assert f"`{name}`" in str(e), e
            else:
                raise AssertionError(f"a table without a column for `{name}` takes writes")
        con.execute("DROP TABLE taken")


def check_updates(con: sqlite3.Connection, tmp: str) -> None:
    """An UPDATE changes the columns that it names, and leaves the rest of the document as it was sent."""
    rng = random.Random(2)
    path = f"{tmp}/kept"
    docs = random_docs(rng, 300)
    docs[1] |= {"brand": ["one"], "year": "2026"}
    docs[2] |= {"brand": [], "price": [7]}
    with TalonNativeIndex.open_or_create(path, schema={"fields": FIELDS}) as index:
        index.upsert(list(docs.values()))
    con.execute(f"CREATE VIRTUAL TABLE kept USING talonsearch(path='{path}')")
    con.execute("CREATE TABLE more(id INTEGER PRIMARY KEY, brand TEXT)")
    con.execute("INSERT INTO more VALUES (3, 'one')")
    values = {
        "title": ["all", "x"],
        "body": ["", "y"],
        "year": [2027, 2026, 0],
        "price": [3, 4.5, None, "[2,1]", "7.25"],
        "brand": ["one", None, '["z","y","z"]', ' ["z"]', "[", " [", "Acme"],
        "made_at": ["2026-03-01", "2026-03-01T10:00:00+02:00", None, '["2026-03-02","2025-01-01"]'],
        "in_stock": [0, 1, None, "[true,false]", "\n\t[true]", "true"],
    }

    def update(where: str, ids: list[int], given: dict[str, object]) -> None:
        sql = ", ".join(f"{name} = ?" for name in given)
        con.execute(f"UPDATE kept SET {sql} WHERE {where}", list(given.values()))
        for i in ids:
            for name, value in given.items():
                is_list = name in OWN and isinstance(value, str) and value.lstrip().startswith("[") and value.strip() != "["
                docs[i][name] = json.loads(value) if is_list else value

    # The same as they show, which is not what is stored.
    update("rowid = 1", [1], {"brand": "one", "year": 2026})
    update("rowid = 2", [2], {"brand": None, "price": 7})
    for _ in range(300):
        i = rng.randrange(3, 290)
        given = {name: rng.choice(values[name]) for name in rng.sample(list(values), rng.randrange(1, 4))}
        if rng.random() < 0.2:
            con.execute("BEGIN")
            update(f"rowid = {i}", [i], given)
            update(f"rowid = {i}", [i], {"body": "again"})
            con.execute("SAVEPOINT a")
            con.execute(f"UPDATE kept SET title = 'undone', price = 1, year = 1 WHERE rowid = {i}")
            con.execute("ROLLBACK TO a")
            con.execute("COMMIT")
        else:
            update(f"rowid BETWEEN {i} AND {i + 2}", [i, i + 1, i + 2], given)
    con.execute("BEGIN")
    update("rowid IN (3, 4)", [3, 4], {"brand": '["one"]', "price": "[2,1]"})
    con.execute("UPDATE kept SET rowid = 1000, title = 'moved' WHERE rowid = 293")
    docs[1000] = docs.pop(293) | {"id": 1000, "title": "moved"}
    con.execute("DELETE FROM kept WHERE rowid = 294")
    con.execute("UPDATE kept SET title = 'too late' WHERE rowid = 294")
    del docs[294]
    con.execute("COMMIT")

    refused = [
        ("INSERT INTO kept(rowid, price) VALUES (1, 'cheap')", "must be a number"),
        ("INSERT INTO kept(rowid, price) VALUES (1, 9e999)", "must be a number"),
        ("INSERT INTO kept(rowid, price) VALUES (1, '[1,18446744073709551617]')", "has more digits"),
        ("UPDATE kept SET made_at = 'soon' WHERE rowid = 1", "must be a date"),
    ]
    for sql, why in refused:
        try:
            con.execute(sql)
        except sqlite3.Error as e:
            assert why in str(e), e
        else:
            raise AssertionError(f"expected this to be refused: {sql}")
    if sqlite3.sqlite_version_info >= (3, 33):
        try:
            con.execute("UPDATE kept SET brand = more.brand FROM more WHERE more.id = kept.rowid")
            docs[3]["brand"] = "one"
        except sqlite3.Error as e:
            assert "does not say which columns" in str(e), e
    con.execute("UPDATE kept SET brand = (SELECT brand FROM more WHERE id = 3) WHERE rowid = 4")
    docs[4]["brand"] = "one"
    con.execute("DROP TABLE kept")
    con.execute("DROP TABLE more")
    with TalonNativeIndex.open(path) as index:
        for i, doc in docs.items():
            stored = index.get_doc(i)
            for name in ("title", "body", "year"):
                # An empty one is left out.
                assert (stored.get(name) or None) == (doc[name] or None), (i, name, stored, doc)
            for name in OWN:
                assert stored.get(name) == doc.get(name), (i, name, stored, doc)
        assert index.get_doc(294) is None


def check_words(con: sqlite3.Connection, tmp: str) -> None:
    """A column that is searched and compared, and an ID that is searched and changes."""
    fields = json.dumps({"sku": "id code", "name": "title", "brand": "text filter"})
    con.execute(f"CREATE VIRTUAL TABLE goods USING talonsearch(path='{tmp}/words', fields='{fields}')")
    con.executemany(
        "INSERT INTO goods(rowid, name, brand) VALUES (?, ?, ?)", [(123, "Mug", "Acme Works"), (200, "Acme", "Bolt")]
    )

    def ids(where: str) -> list[int]:
        return [row[0] for row in con.execute(f"SELECT rowid FROM goods WHERE {where} ORDER BY rowid")]

    for where, wanted in (
        ("brand MATCH 'acme'", [123]),
        ("brand MATCH 'acme' AND brand = 'Acme Works'", [123]),
        ("brand MATCH 'acme' AND brand = 'Bolt'", []),
        ("brand = 'Acme Works'", [123]),
        ("brand MATCH 'mug'", []),
        ("name MATCH 'acme'", [200]),
        ("goods MATCH '123'", [123]),
    ):
        assert ids(where) == wanted, (where, ids(where))
    for change in ("rowid = 456", "rowid = 789, name = 'Cup'"):
        old = ids("brand = 'Acme Works'")[0]
        con.execute(f"UPDATE goods SET {change} WHERE rowid = {old}")
        new = ids("brand = 'Acme Works'")[0]
        assert new != old and ids(f"goods MATCH '{old}'") == [] and ids(f"goods MATCH '{new}'") == [new], change
    con.execute("DROP TABLE goods")
    fields = json.dumps({"name": "text", "brand": "text filter"})
    con.execute(f"CREATE VIRTUAL TABLE goods USING talonsearch(path='{tmp}/shared', fields='{fields}')")
    try:
        ids("brand MATCH 'acme'")
    except sqlite3.Error as error:
        assert "a search cannot be in the column `brand` alone" in str(error), error
    else:
        raise AssertionError("a search in one of two columns of texts was not refused")
    con.execute("DROP TABLE goods")


OPERANDS = {"title": "title", "tenant_id": "customer", "category": "filter", "status": "filter", "year": "number"}


def check_operands(con: sqlite3.Connection, tmp: str) -> None:
    """Every comparison with the row ID, the customer, a text or a number gives what it gives on an ordinary table."""
    columns = "(id INTEGER PRIMARY KEY, tenant_id INTEGER, category TEXT, status TEXT, year INTEGER)"
    con.execute(f"CREATE VIRTUAL TABLE ours USING talonsearch(path='{tmp}/operands', fields='{json.dumps(OPERANDS)}')")
    con.execute(f"CREATE TABLE theirs{columns}")
    numbers = [0, 1, 2, 3, 2025, 2026, 2027, 2**32 - 1]
    texts = ["", "1", "01", "1.0", "1.5", "2026", "law", "2026abc"]
    for i in range(200):
        # A document without a customer is one of customer 0 for the engine, and NULL is not 0 in SQL.
        customer = None if i % 24 == 0 else numbers[i % 8]
        row = (i, customer, texts[i % 7], texts[i % 5], numbers[i // 8 % 8])
        con.execute("INSERT INTO ours(rowid, tenant_id, category, status, year) VALUES (?, ?, ?, ?, ?)", row)
        # An empty text is no value.
        con.execute("INSERT INTO theirs VALUES (?, ?, ?, ?, ?)", [None if value == "" else value for value in row])

    operands = [None, *numbers, -1, 2**32, 2**63 - 1, -(2**63), *texts, " 2026 ", "2026.5", "1e0", "-1", "soon", b"1", b""]
    operands += [n + part for n in (-1, 0, 1, 2025, 2026, 2**32 - 1) for part in (0.0, 0.5, -0.5)]
    operands += [1e300, -1e300, float("inf"), float("-inf"), 2.0**63]
    names = {"id": "rowid", "tenant_id": "tenant_id", "category": "category", "status": "status", "year": "year"}
    ways = ["{} = ?1", "?1 = {}", "{} < ?1", "{} <= ?1", "{} > ?1", "{} >= ?1", "?1 < {}", "{} != ?1", "{} IS ?1"]
    ways += ["{} BETWEEN ?1 AND 2026.5", "{} IN (?1, 1.5, 2025)", "{} > 0.5 AND {} <= ?1", "{} = CAST(?1 AS TEXT)"]
    for (name, ours), way, value in itertools.product(names.items(), ways, operands):
        # With a limit, the index leaves rows out by itself.
        for tail in ("", " LIMIT 1000", " AND year >= 1 LIMIT 1000"):
            got = con.execute(f"SELECT rowid FROM ours WHERE {way.replace('{}', ours)}{tail}", [value]).fetchall()
            want = con.execute(f"SELECT id FROM theirs WHERE {way.replace('{}', name)}{tail}", [value]).fetchall()
            assert sorted(got) == sorted(want), (ours, way, value, tail, len(got), len(want))
    asked = ("tenant_id = 0", "tenant_id = 0 AND {} = 8", "tenant_id = 0 AND {} = 24", "tenant_id IN (0, 1)", "tenant_id IS NULL")
    orders = ("", " ORDER BY {} LIMIT 3", " ORDER BY {} DESC LIMIT 5 OFFSET 4", " ORDER BY {} LIMIT 9 OFFSET 20", " ORDER BY year, {} LIMIT 7")
    for where, order in itertools.product(asked, orders):
        sql = "SELECT {}, tenant_id FROM table WHERE " + where + order
        got = con.execute(sql.replace("{}", "rowid").replace("table", "ours")).fetchall()
        want = con.execute(sql.replace("{}", "id").replace("table", "theirs")).fetchall()
        assert (got if order else sorted(got)) == (want if order else sorted(want)), (sql, got, want)

    # A column of another table brings its own kind into the comparison.
    con.execute("CREATE TABLE others(a INTEGER, b TEXT, c REAL, d NUMERIC, e)")
    con.executemany("INSERT INTO others VALUES (?1, ?1, ?1, ?1, ?1)", [[value] for value in operands])
    for (name, ours), way, other in itertools.product(names.items(), ["=", "<", ">="], "abcde"):
        join = "SELECT o.rowid, t.{} FROM others AS o CROSS JOIN {} AS t ON t.{} " + way + f" o.{other}"
        got = con.execute(join.format("rowid", "ours", ours)).fetchall()
        assert sorted(got) == sorted(con.execute(join.format("id", "theirs", name))), (ours, way, other)

    rows = con.execute("SELECT count(*) FROM ours").fetchone()
    for sql in ("DELETE FROM ours WHERE rowid = 1.5", "UPDATE ours SET title = 'x' WHERE year = 2026.5"):
        con.execute(sql)
    assert con.execute("SELECT count(*) FROM ours").fetchone() == rows
    assert con.execute("SELECT rowid FROM ours WHERE title = 'x'").fetchall() == []
    for sql in (
        "INSERT INTO ours(rowid, title) VALUES (1.5, 'x')",
        "INSERT INTO ours(rowid, title) VALUES ('one', 'x')",
        "UPDATE ours SET rowid = 7.5 WHERE rowid = 7",
        "INSERT INTO ours(rowid, tenant_id) VALUES (900, 7.5)",
        "INSERT INTO ours(rowid, tenant_id) VALUES (900, 'acme')",
        "INSERT INTO ours(rowid, tenant_id) VALUES (900, '\u00a07')",
        "INSERT INTO ours(rowid, tenant_id) VALUES (900, '+7')",
        "INSERT INTO ours(rowid, tenant_id) VALUES (900, '7.0')",
        "INSERT INTO ours(rowid, year) VALUES (900, 'soon')",
        "INSERT INTO ours(rowid, year) VALUES (900, '2026abc')",
        "INSERT INTO ours(rowid, year) VALUES (900, '7 days')",
        "INSERT INTO ours(rowid, year) VALUES (900, x'323032362d3033')",
    ):
        try:
            con.execute(sql)
        except sqlite3.Error:
            pass
        else:
            raise AssertionError(f"expected this to be refused: {sql}")
    con.execute("INSERT INTO ours(rowid, tenant_id, year) VALUES ('900', 7.0, '2026')")
    assert con.execute("SELECT rowid, tenant_id, year FROM ours WHERE rowid = 900").fetchall() == [(900, 7, 2026)]
    con.execute("INSERT INTO theirs(id, tenant_id, year) VALUES (900, 7, 2026)")
    # Only the rows that are found are changed, also when the engine finds more.
    for sql in ("UPDATE {} SET status = 'seen' WHERE tenant_id = 0", "DELETE FROM {} WHERE tenant_id = 0"):
        for table in ("ours", "theirs"):
            con.execute(sql.format(table))
        got = con.execute("SELECT rowid, tenant_id, status FROM ours ORDER BY rowid").fetchall()
        assert got == con.execute("SELECT id, tenant_id, status FROM theirs ORDER BY id").fetchall(), sql
    for table in ("ours", "theirs", "others"):
        con.execute(f"DROP TABLE {table}")
    check_customers_of_others(con, tmp)


def check_customers_of_others(con: sqlite3.Connection, tmp: str) -> None:
    """Other programs can send a customer as a text. An empty one is customer 0 for the engine, and a text in SQL."""
    sent = [0, 7, None, "", "  ", "\t", "0", "00", " 0 ", "7", " 7 ", 0.0, 7.0, "\v7\r"]
    path = f"{tmp}/customers"
    with TalonNativeIndex.open_or_create(path, schema={"fields": {"shop": "customer", "name": "title"}}) as index:
        index.upsert([{"id": i, "shop": shop, "name": "mug"} for i, shop in enumerate(sent)])
        index.upsert([{"id": len(sent), "name": "mug"}])
    con.execute(f"CREATE VIRTUAL TABLE ours USING talonsearch(path='{path}')")
    con.execute("CREATE TABLE theirs(id INTEGER PRIMARY KEY, shop INTEGER)")
    con.executemany("INSERT INTO theirs VALUES (?, ?)", enumerate([*sent, None]))
    if sqlite3.sqlite_version_info >= (3, 46):
        for value in ("7", "'7'", "7.0"):
            plan = con.execute(f"EXPLAIN QUERY PLAN SELECT rowid FROM ours WHERE ours MATCH 'mug' AND shop = {value} LIMIT 2 OFFSET 1").fetchall()
            assert "k000" in str(plan), plan  # The index gets the limit.
    for value in (0, "", 7, "\u00a07", None):
        sql = "SELECT rowid FROM {} WHERE shop = ? ORDER BY rowid LIMIT 2 OFFSET 1"
        assert con.execute(sql.format("ours"), (value,)).fetchall() == con.execute(sql.format("theirs"), (value,)).fetchall()
    terms = ["shop = 0", "shop = '0'", "shop = 7", "shop = ''", "shop = '  '", "shop = '\u00a07'",
             "shop IN (0, 7)", "shop IN ('', 7, '\u00a07')", "shop IS NULL"]
    for term in terms:
        for more in ["", " ORDER BY rowid LIMIT 3 OFFSET 1", *[f" AND rowid = {i}" for i in range(len(sent) + 1)]]:
            sql = "SELECT rowid FROM {} WHERE " + term + more
            got = con.execute(sql.format("ours")).fetchall()
            want = con.execute(sql.format("theirs")).fetchall()
            assert sorted(got) == sorted(want), (sql, got, want)
        con.execute("BEGIN")
        for table in ("ours", "theirs"):
            con.execute(f"DELETE FROM {table} WHERE {term}")
        for i in range(len(sent) + 1):
            sql = "SELECT rowid FROM {} WHERE rowid = ?"
            assert con.execute(sql.format("ours"), (i,)).fetchall() == con.execute(
                sql.format("theirs"), (i,)).fetchall(), (term, i)
        con.execute("ROLLBACK")
    assert len(con.execute("SELECT rowid FROM ours WHERE ours MATCH 'mug' AND shop = 0").fetchall()) == 5
    for table in ("ours", "theirs"):
        con.execute(f"DROP TABLE {table}")


def check_own_writes(con: sqlite3.Connection, tmp: str) -> None:
    """A row that is looked up by its ID is as this transaction has it so far."""
    con.execute(f"CREATE VIRTUAL TABLE w USING talonsearch(path='{tmp}/writes', fields='{json.dumps({"tenant_id": "customer", "title": "title", "body": "text"})}')")
    con.execute("CREATE TABLE ids(id INTEGER)")
    con.execute("INSERT INTO ids VALUES (1), (42)")
    con.execute("INSERT INTO w(rowid, title, tenant_id) VALUES (1, 'old', 7)")

    def row(i: int, more: str = "") -> list[tuple]:
        return con.execute(f"SELECT title, body, tenant_id FROM w WHERE rowid = ?{more}", [i]).fetchall()

    con.execute("BEGIN")
    con.execute("INSERT INTO w(rowid, title, tenant_id) VALUES (42, 'new', 8)")
    con.execute("UPDATE w SET body = 'more' WHERE rowid = 42")
    con.execute("UPDATE w SET title = title || '!' WHERE rowid IN (SELECT id FROM ids)")
    assert row(42) == [("new!", "more", 8)] and row(1) == [("old!", None, 7)]
    assert row(42, " AND tenant_id = 8") == row(42) and row(42, " AND tenant_id = 7") == []
    con.execute("SAVEPOINT a")
    con.execute("DELETE FROM w WHERE rowid = 42")
    con.execute("UPDATE w SET rowid = 2 WHERE rowid = 1")
    assert (row(42), row(1), row(2)) == ([], [], [("old!", None, 7)])
    con.execute("ROLLBACK TO a")
    assert (row(42), row(1), row(2)) == ([("new!", "more", 8)], [("old!", None, 7)], [])
    con.execute("COMMIT")
    assert con.execute("SELECT rowid, title, body FROM w ORDER BY rowid").fetchall() == [(1, "old!", None), (42, "new!", "more")]
    con.execute("BEGIN")
    con.execute("DELETE FROM w WHERE rowid = 1")
    assert row(1) == []
    con.execute("ROLLBACK")
    assert row(1) == [("old!", None, 7)]
    con.execute("DROP TABLE w")
    con.execute("DROP TABLE ids")


def check_older_savepoints(con: sqlite3.Connection, tmp: str) -> None:
    """A rollback to a savepoint from before the first write to a table takes back all its writes."""
    for name in "xy":
        con.execute(f"CREATE VIRTUAL TABLE {name} USING talonsearch(path='{tmp}/older-{name}')")

    def ids() -> tuple[list[int], list[int]]:
        """What each table has, as far as a lookup by ID, a search and a client can see."""
        looked_up = [[i for i in range(9) if con.execute(f"SELECT 1 FROM {t} WHERE rowid = ?", [i]).fetchall()] for t in "xy"]
        if not con.in_transaction:
            for name, want in zip("xy", looked_up):
                assert [row[0] for row in con.execute(f"SELECT rowid FROM {name} ORDER BY rowid")] == want
                with TalonNativeIndex.open_read_only_live(f"{tmp}/older-{name}") as index:
                    assert [i for i in range(9) if index.get_doc(i)] == want
        return tuple(looked_up)

    def write(table: str, i: int) -> None:
        con.execute(f"INSERT INTO {table}(rowid, title) VALUES (?, 'mug')", [i])

    # The outermost, which is the transaction itself.
    con.execute("SAVEPOINT a")
    write("x", 1)
    con.execute("ROLLBACK TO a")
    assert ids() == ([], [])
    write("x", 2)
    con.execute("ROLLBACK TO a")
    write("y", 3)
    con.execute("RELEASE a")
    assert ids() == ([], [3])
    # Several from before the first write, with and without a transaction around them.
    for begin, end in (("BEGIN", "COMMIT"), ("SAVEPOINT z", "RELEASE z")):
        for back in "abc":
            for sql in (begin, "SAVEPOINT a", "SAVEPOINT b", "SAVEPOINT c"):
                con.execute(sql)
            write("x", 4)
            con.execute("SAVEPOINT d")
            write("x", 5)
            write("y", 5)
            con.execute("ROLLBACK TO d")
            assert ids() == ([4], [3]), back
            write("y", 6)
            con.execute(f"ROLLBACK TO {back}")
            assert ids() == ([], [3]), back
            write("x", 7)
            assert ids() == ([7], [3]), back
            con.execute(end)
            assert ids() == ([7], [3]), back
            con.execute("DELETE FROM x WHERE rowid = 7")
    # One that a table knows stays where it is.
    con.execute("BEGIN")
    write("x", 1)
    con.execute("SAVEPOINT a")
    write("x", 2)
    write("y", 2)
    con.execute("ROLLBACK TO a")
    con.execute("COMMIT")
    assert ids() == ([1], [3])
    for name in "xy":
        con.execute(f"DROP TABLE {name}")


def check_failed_commits(tmp: str) -> None:
    """A COMMIT that fails leaves the indexes and the database as they were."""
    db = f"{tmp}/commits.db"
    con, other = sqlite3.connect(db, isolation_level=None, timeout=0), sqlite3.connect(db, isolation_level=None)
    con.enable_load_extension(True)
    con.load_extension(str(resolve_lib().with_suffix("")))
    con.execute("CREATE TABLE plain(id INTEGER)")
    names = ["small", "large"]
    for name in names:
        con.execute(f"CREATE VIRTUAL TABLE {name} USING talonsearch(path='{tmp}/commits-{name}')")
        con.executemany(f"INSERT INTO {name}(rowid, title) VALUES (?, 'old')", [[1], [2]])
    con.execute("INSERT INTO large(rowid, title, body) VALUES (3, 'old', ?)", ["x" * 200_000])

    def rows() -> list[list[tuple]]:
        found = []
        for name in names:
            found.append(con.execute(f"SELECT rowid, title FROM {name} ORDER BY rowid").fetchall())
            with TalonNativeIndex.open_read_only_live(f"{tmp}/commits-{name}") as index:
                assert [(i, index.get_doc(i)["title"]) for i in range(20) if index.get_doc(i)] == found[-1]
        return [*found, other.execute("SELECT id FROM plain").fetchall()]

    before = rows()

    def change() -> None:
        con.execute("BEGIN")
        con.execute("INSERT INTO plain VALUES (1)")
        for name in names:
            con.execute(f"UPDATE {name} SET rowid = 11, title = 'moved' WHERE rowid = 1")
            con.execute(f"UPDATE {name} SET title = 'new' WHERE rowid = 2")
            con.execute(f"INSERT INTO {name}(rowid, title, body) VALUES (12, 'new', ?)", ["y" * 20_000])

    def refused(sql: str, why: str) -> None:
        try:
            con.execute(sql)
        except sqlite3.Error as e:
            assert why in str(e), e
        else:
            raise AssertionError(f"{sql} worked, although: {why}")

    try:
        import resource
    except ImportError:
        resource = None  # Windows has no limit for the size of a file.
    if resource:
        # The first index takes its writes, and the log of the second is at the limit.
        limits = resource.getrlimit(resource.RLIMIT_FSIZE)
        change()
        resource.setrlimit(resource.RLIMIT_FSIZE, (200_100, limits[1]))
        try:
            refused("COMMIT", "File too large")
            assert not con.in_transaction
            refused("INSERT INTO large(rowid, title, body) VALUES (4, 'new', 'yyyyyyyyyyyyyyy')", "File too large")
        finally:
            resource.setrlimit(resource.RLIMIT_FSIZE, limits)
        assert rows() == before, rows()

    def locked() -> None:
        """Somebody reads the database, so SQLite cannot write its file. The indexes have the rows already."""
        reading = other.execute("SELECT 1 FROM sqlite_master")
        reading.fetchone()
        refused("COMMIT", "locked")
        assert con.in_transaction
        reading.close()

    if resource:
        # A small write, and then a large one that finds no room. There is room to take back the small one.
        con.execute("BEGIN")
        con.execute("INSERT INTO plain VALUES (1)")
        con.execute("INSERT INTO large(rowid, title) VALUES (5, 'new')")
        locked()
        con.execute("UPDATE large SET title = 'new' WHERE rowid = 3")
        largest = max(f.stat().st_size for f in Path(f"{tmp}/commits-large").rglob("*") if f.is_file())
        resource.setrlimit(resource.RLIMIT_FSIZE, (largest + 50_000, limits[1]))
        try:
            refused("COMMIT", "File too large")
        finally:
            resource.setrlimit(resource.RLIMIT_FSIZE, limits)
        assert rows() == before, rows()
    # A savepoint from before the refused COMMIT.
    con.execute("BEGIN")
    con.execute("INSERT INTO plain VALUES (1)")
    con.executemany("INSERT INTO small(rowid, title) VALUES (?, 'new')", [[5], [6]])
    con.execute("SAVEPOINT a")
    locked()
    con.execute("INSERT INTO small(rowid, title) VALUES (7, 'new')")
    con.execute("ROLLBACK TO a")
    con.execute("COMMIT")
    assert rows() == [[*before[0], (5, "new"), (6, "new")], before[1], [(1,)]], rows()
    con.execute("DELETE FROM small WHERE rowid > 4")
    con.execute("DELETE FROM plain")
    assert rows() == before, rows()

    for end in ("ROLLBACK", "COMMIT"):
        change()
        locked()
        con.execute("INSERT INTO small(rowid, title) VALUES (13, 'later')")
        con.execute(end)
        if end == "ROLLBACK":
            assert rows() == before, rows()
    after = [(2, "new"), (11, "moved"), (12, "new")]
    assert rows() == [[*after, (13, "later")], [(2, "new"), (3, "old"), *after[1:]], [(1,)]], rows()
    con.close()
    other.close()
    # Read from the log again.
    with TalonNativeIndex.open(f"{tmp}/commits-small") as index:
        assert [i for i in range(20) if index.get_doc(i)] == [2, 11, 12, 13]


def check_own_columns_in_a_transaction(con: sqlite3.Connection, tmp: str) -> None:
    """No number of a column is rounded, and an UPDATE goes on from the row so far."""
    con.execute(f"""CREATE VIRTUAL TABLE o USING talonsearch(path='{tmp}/both', fields='{json.dumps(FIELDS)}')""")
    con.execute("INSERT INTO o(rowid, year, price) VALUES (1, 2026, 1), (2, 2026, 1.5), (3, 2027, 2)")

    def ids(where: str) -> list[int]:
        return [row[0] for row in con.execute(f"SELECT rowid FROM o WHERE {where} ORDER BY rowid")]

    for where, want in (
        ("price = 1.5", [2]),
        ("price = 1.25", []),
        ("price > 1.25", [2, 3]),
        ("price <= 1.75 AND year < 2026.5", [1, 2]),
        ("price = 1.5 AND year = 2026.5", []),
        ("price = 1.5 AND rowid = 2.0", [2]),
        ("price = 1.5 AND rowid = 2.5", []),
        ("price >= 1.5 AND year > 2026.5 LIMIT 5", [3]),
    ):
        assert ids(where.replace(" LIMIT 5", "")) == want, where
        assert sorted(row[0] for row in con.execute(f"SELECT rowid FROM o WHERE {where}")) == want, where

    def row(i: int, more: str = "") -> list[tuple]:
        return con.execute(f"SELECT title, year, price, brand, made_at FROM o WHERE rowid = {i}{more}").fetchall()

    con.execute("BEGIN")
    con.execute("INSERT INTO o(rowid, title, year, price, brand) VALUES (42, 'mug', '2026', 1.5, '[\"b\",\"a\"]')")
    con.execute("UPDATE o SET price = price + 0.25 WHERE rowid = 42")
    con.execute("UPDATE o SET made_at = '2026-03-01' WHERE rowid = 42 AND price = 1.75")
    con.execute("UPDATE o SET title = 'missed' WHERE rowid = 42 AND price = 1.5")
    want = [("mug", 2026, 1.75, '["a","b"]', "2026-03-01T00:00:00.000Z")]
    assert row(42) == row(42, " AND price > 1.5 AND year < 2026.5") == want, row(42)
    assert row(42, " AND price = 1.5") == []
    con.execute("COMMIT")
    assert row(42) == want and ids("price = 1.75") == [42]
    con.execute("DROP TABLE o")
    with TalonNativeIndex.open(f"{tmp}/both") as index:
        # The list is as it was sent, not as the column shows it.
        assert index.get_doc(42)["brand"] == ["b", "a"]


def check_other_columns(con: sqlite3.Connection, tmp: str) -> None:
    """Columns that a search cannot compare: texts, HTML and fields that are only kept."""
    # What SQL shows in another way stays as it was sent when an UPDATE leaves it alone.
    fields = '{"name": "title", "page": "html", "tag": "text", "note": "text", "extra": "keep", "sku": "code"}'
    con.execute(f"CREATE VIRTUAL TABLE pages USING talonsearch(path='{tmp}/pages', fields='{fields}')")
    page = ("One", "<p>big <b>mug</b></p>", '["red","blue"]', "note", '{"a":[1,true]}', "AB-1")
    con.execute("INSERT INTO pages(rowid, name, page, tag, note, extra, sku) VALUES (1, ?, ?, ?, ?, ?, ?)", page)
    con.execute("UPDATE pages SET name = 'Two' WHERE rowid = 1")
    assert con.execute("SELECT * FROM pages WHERE pages MATCH '\"big mug\"'").fetchall() == [("Two", *page[1:])]
    assert con.execute("SELECT rowid FROM pages WHERE sku MATCH 'AB'").fetchall() == [(1,)]
    assert con.execute("SELECT rowid FROM pages WHERE pages MATCH '@text blue'").fetchall() == [(1,)]
    for sql, why in (
        ("SELECT * FROM pages WHERE page MATCH 'mug'", "a search cannot be in the column `page` alone"),
        ("SELECT * FROM pages WHERE extra MATCH 'a'", "a search cannot be in the column `extra` alone"),
        (f"CREATE VIRTUAL TABLE w USING talonsearch(path='{tmp}/w', stemmer='none')", "the options are path, fields, language"),
        (f"CREATE VIRTUAL TABLE w USING talonsearch(path='{tmp}/w', filters='x')", "the options are path, fields, language"),
        (f"CREATE VIRTUAL TABLE w USING talonsearch(path='{tmp}/w', fields='{{\"a\": \"numbr\"}}')", "did you mean `number`"),
    ):
        try:
            # After a CREATE that failed, a connection opens its other tables anew.
            other = connect() if sql.startswith("CREATE") else con
            other.execute(sql).fetchall()
        except sqlite3.Error as e:
            assert why in str(e), e
        else:
            raise AssertionError(f"expected this to be refused: {sql}")
    con.execute("DROP TABLE pages")

    # A table that cannot be made leaves no index behind, so the same path takes the right settings.
    path, other = f"{tmp}/texts", connect()
    try:
        other.execute(f"CREATE VIRTUAL TABLE w USING talonsearch(path='{path}', fields='{{\"sku\": \"text_id\"}}')")
    except sqlite3.Error as e:
        assert "SQLite row IDs are whole numbers" in str(e), e
    else:
        raise AssertionError("expected text IDs to be refused")
    assert not os.path.exists(path)
    other = connect()
    other.execute(f"CREATE VIRTUAL TABLE w USING talonsearch(path='{path}', fields='{{\"sku\": \"id\"}}')")
    other.execute("DROP TABLE w")

    path = f"{tmp}/others"
    fields = {"title": "title", "body": "html", "code": "text", "more": "keep"}
    more = [{"a": [1, True]}, "[1]", 2.0, True, None]
    docs = {
        i: {"id": i, "title": f"t{i}", "body": f"<b>b</b>{i}", "code": [f"c{i}", "x"], "more": more[i % 5]}
        for i in range(50)
    }
    with TalonNativeIndex.open_or_create(path, schema={"fields": fields}) as index:
        index.upsert(list(docs.values()))
    con.execute(f"CREATE VIRTUAL TABLE others USING talonsearch(path='{path}')")
    con.execute("UPDATE others SET title = 'all' WHERE rowid >= 20")
    con.execute("UPDATE others SET body = 'new' WHERE rowid = 3")
    con.execute("DROP TABLE others")
    with TalonNativeIndex.open(path) as index:
        for i, doc in docs.items():
            doc |= ({"title": "all"} if i >= 20 else {}) | ({"body": "new"} if i == 3 else {})
            stored = index.get_doc(i)
            assert all(stored.get(name) == value for name, value in doc.items()), (stored, doc)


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

        check_wide_rows(con, tmp)
        check_own_fields(con, tmp)
        for lists, empty, place in itertools.product((False, True), (False, True), ("memory", "both", "disk")):
            check_order_and_lower_ends(con, tmp, lists, empty, place)
        check_marks(con, tmp)
        check_quotes(con, tmp)
        check_taken_names(con, tmp)
        check_updates(con, tmp)
        check_operands(con, tmp)
        check_words(con, tmp)
        check_own_writes(con, tmp)
        check_older_savepoints(con, tmp)
        check_failed_commits(tmp)
        check_own_columns_in_a_transaction(con, tmp)
        check_other_columns(con, tmp)

        fields = json.dumps(
            {
                "tenant_id": "customer",
                "category": "filter",
                "status": "filter",
                "year": "number",
                "code": "code",
                "title": "title",
                "body": "text",
            }
        )
        con.execute(
            f"CREATE VIRTUAL TABLE docs USING talonsearch(path='{idx}', language='english', fields='{fields}')"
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
            "SELECT rowid FROM docs WHERE query = '*' AND filter = '{\"status\":{\"not\":\"draft\"}}' "
            "AND sort_by = '-id'"
        ).fetchall()
        assert jrows == [(3,), (1,)]

        crows = con.execute(
            "SELECT rowid FROM docs WHERE query = '*' AND tenant_id = 10 "
            "AND filter = '{\"status\":{\"not\":\"draft\"}}'"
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
            f"CREATE VIRTUAL TABLE docs_ro USING talonsearch(path='{idx}', mode='ro_live', "
            "search_timeout_ms='0')"
        )
        try:
            con2.execute(
                f"CREATE VIRTUAL TABLE wrong USING talonsearch(path='{idx}', mode='ro_live', "
                "search_timeout_ms='soon')"
            )
            raise AssertionError("a limit that is no number passed")
        except sqlite3.OperationalError as e:
            assert "whole milliseconds" in str(e), e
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
        for given in (None, "", [None]):
            try:
                rows = con.execute(
                    "SELECT rowid FROM docs WHERE filter = ?", (json.dumps({"tenant_id": given}),)
                ).fetchall()
                raise AssertionError(f"the customer {given!r} in `filter` returned {rows}")
            except sqlite3.OperationalError as e:
                assert "filter `tenant_id` has no value" in str(e), e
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

        # An index that a client made, whose fields SQL reads and writes by their names.
        path = Path(tmp) / "mapped"
        fields = {"nr": "id", "name": "title", "live": "filter"}
        with TalonNativeIndex.open_or_create(path, schema={"fields": fields}) as idx:
            idx.upsert({"nr": 1, "name": "Mug", "live": True})
        con3 = connect()
        con3.execute(f"CREATE VIRTUAL TABLE m USING talonsearch(path='{path}')")
        con3.execute("UPDATE m SET name = 'Cup' WHERE rowid = 1")
        con3.execute("INSERT INTO m(rowid, name, live) VALUES (2, 'Pan', 'false')")
        assert con3.execute("SELECT rowid, name, live FROM m ORDER BY rowid").fetchall() == [
            (1, "Cup", "true"),
            (2, "Pan", "false"),
        ]
        assert con3.execute("SELECT rowid FROM m WHERE live = 'true'").fetchall() == [(1,)]
        con3.close()
        with TalonNativeIndex.open_or_create(path) as idx:
            assert idx.get_doc(1) == {"nr": 1, "name": "Cup", "live": True}

        # Schema-enforced require_customer_filter: row-ID lookups (present and absent, with and
        # without MATCH) and LIMIT 0 must refuse unscoped queries while allowing scoped ones.
        strict_path = Path(tmp) / "strict_tenant"
        strict_schema = {
            "fields": {"title": "title", "shop": "customer"},
            "require_customer_filter": True,
        }
        with TalonNativeIndex.open_or_create(strict_path, schema=strict_schema) as idx:
            idx.upsert([
                {"id": 1, "title": "enamel mug", "shop": 7},
                {"id": 2, "title": "ceramic mug", "shop": 8},
            ])
        con4 = connect()
        con4.execute(f"CREATE VIRTUAL TABLE strict USING talonsearch(path='{strict_path}')")
        for bad_sql in (
            "SELECT rowid FROM strict WHERE rowid = 1",
            "SELECT rowid FROM strict WHERE rowid = 999",
            "SELECT rowid FROM strict WHERE strict MATCH 'mug' AND rowid = 1",
            "SELECT rowid FROM strict WHERE strict MATCH 'mug' AND rowid = 999",
            "SELECT rowid FROM strict WHERE strict MATCH 'mug'",
            "SELECT rowid FROM strict LIMIT 1",
            """SELECT rowid FROM strict WHERE filter = '{"id": []}'""",
            """SELECT rowid FROM strict WHERE filter = '{"id": [1]}' AND rowid = 2""",
        ):
            try:
                con4.execute(bad_sql).fetchall()
            except sqlite3.Error as e:
                assert "require_customer_filter" in str(e) and "`shop`" in str(e), (bad_sql, e)
            else:
                raise AssertionError(f"unscoped query should fail: {bad_sql}")

        # Empty primary-ID filters must still validate trailing constraints.
        for bad_switch_sql in (
            """SELECT rowid FROM strict WHERE filter = '{"id": []}' AND allow_typos = 99""",
            """SELECT rowid FROM strict WHERE filter = '{"id": [], "shop": 7}' AND allow_typos = 99""",
        ):
            try:
                con4.execute(bad_switch_sql).fetchall()
            except sqlite3.Error as e:
                assert "allow_typos" in str(e), (bad_switch_sql, e)
            else:
                raise AssertionError(f"invalid allow_typos should fail: {bad_switch_sql}")

        # Supplying customer scope alongside empty/disjoint primary-ID filters succeeds with 0 rows.
        for empty_scoped_sql in (
            """SELECT rowid FROM strict WHERE filter = '{"id": []}' AND shop = 7""",
            """SELECT rowid FROM strict WHERE filter = '{"id": [], "shop": 7}'""",
            """SELECT rowid FROM strict WHERE filter = '{"id": [1]}' AND rowid = 2 AND shop = 7""",
        ):
            assert con4.execute(empty_scoped_sql).fetchall() == [], empty_scoped_sql
        assert con4.execute(
            """SELECT rowid FROM strict WHERE filter = '{"id": [1]}' AND rowid = 1 AND shop = 7"""
        ).fetchall() == [(1,)]

        assert con4.execute("SELECT rowid FROM strict WHERE rowid = 1 AND shop = 7").fetchall() == [(1,)]
        assert con4.execute("SELECT rowid FROM strict WHERE rowid = 1 AND shop = 8").fetchall() == []
        assert con4.execute("SELECT rowid FROM strict WHERE rowid = 999 AND shop = 7").fetchall() == []
        assert con4.execute(
            "SELECT rowid FROM strict WHERE strict MATCH 'mug' AND rowid = 1 AND shop = 7"
        ).fetchall() == [(1,)]
        assert con4.execute(
            "SELECT rowid FROM strict WHERE strict MATCH 'mug' AND rowid = 1 AND shop = 8"
        ).fetchall() == []
        assert con4.execute(
            "SELECT rowid FROM strict WHERE strict MATCH 'mug' AND rowid = 999 AND shop = 7"
        ).fetchall() == []
        assert con4.execute(
            "SELECT rowid FROM strict WHERE strict MATCH 'mug' AND shop = 7"
        ).fetchall() == [(1,)]
        assert con4.execute(
            """SELECT rowid FROM strict WHERE strict MATCH 'mug' AND filter = '{"shop":[7,8]}' ORDER BY rowid"""
        ).fetchall() == [(1,), (2,)]
        assert con4.execute("SELECT rowid FROM strict WHERE shop = 7 LIMIT 0").fetchall() == []

        # Join against another table supplying the customer column: xBestIndex must reject
        # join orders where shop equality is unusable so rowid + customer join works.
        con4.execute("CREATE TABLE allowed_shops(id INTEGER PRIMARY KEY)")
        con4.execute("INSERT INTO allowed_shops VALUES (7)")
        assert con4.execute(
            "SELECT s.title FROM strict s JOIN allowed_shops a ON s.shop = a.id WHERE s.rowid = 1"
        ).fetchall() == [("enamel mug",)]
        assert con4.execute(
            "SELECT s.title FROM strict s JOIN allowed_shops a ON s.shop = a.id WHERE s.rowid = 2"
        ).fetchall() == []
        assert con4.execute(
            "SELECT s.rowid, s.title FROM strict s JOIN allowed_shops a ON s.shop = a.id ORDER BY s.rowid"
        ).fetchall() == [(1, "enamel mug")]
        # Standalone unscoped rowid lookup still fails.
        try:
            con4.execute("SELECT title FROM strict WHERE rowid = 1").fetchall()
        except sqlite3.Error as e:
            assert "require_customer_filter" in str(e), e
        else:
            raise AssertionError("standalone unscoped rowid lookup should fail")
        con4.close()

    print(f"SQLite extension tests passed ({ver})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

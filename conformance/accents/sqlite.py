"""Asks an index the searches of a file through SQLite and prints the hits. A search with options that
SQL has no place for gives null. usage: sqlite.py <extension> <index> <file>"""

import json
import sqlite3
import sys

db = sqlite3.connect(":memory:")
db.enable_load_extension(True)
db.load_extension(sys.argv[1])
db.execute(f"CREATE VIRTUAL TABLE docs USING talonsearch(path='{sys.argv[2]}', mode='ro_live')")
with open(sys.argv[3], encoding="utf-8") as f:
    asked = json.load(f)
answers = []
for q, options in asked["searches"]:
    status = options.get("filter", {}).get("status")
    if set(options) - {"filter", "highlight"}:
        answers.append(None)
        continue
    sql = "SELECT rowid, snippet, highlighted_title FROM docs WHERE docs MATCH ?"
    found = db.execute(sql + " AND status = ?", (q, status)) if status else db.execute(sql, (q,))
    names = ("id", "snippet", "highlighted_title")
    answers.append({"hits": [dict(zip(names, row)) for row in found]})
print(json.dumps({"searches": answers}))

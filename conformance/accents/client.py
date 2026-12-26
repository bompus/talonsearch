"""Asks an index the searches of a file and prints the answers. usage: client.py <repository> <index> <file>"""

import json
import sys

sys.path.insert(0, f"{sys.argv[1]}/packages/python/src")
from talonsearch import TalonNativeIndex  # noqa: E402

with open(sys.argv[3], encoding="utf-8") as f:
    asked = json.load(f)
with TalonNativeIndex.open_read_only_live(sys.argv[2]) as index:
    answers = {
        "searches": [index.search(q, **options) for q, options in asked["searches"]],
        "structured": [index.search_structured(request) for request in asked["structured"]],
        "completions": [index.complete(q) for q in asked["completions"]],
    }
print(json.dumps(answers))

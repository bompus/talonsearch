"""Input handling shared by the HTTP and native clients."""

from __future__ import annotations

import json
from collections.abc import Iterable, Iterator, Mapping
from typing import Any, Union

DocId = Union[int, str]
Doc = Mapping[str, Any]

_MAX_BATCH_DOCS = 20_000
_MAX_BATCH_BYTES = 16 * 1024 * 1024


def validate_doc_id(doc_id: DocId) -> DocId:
    if isinstance(doc_id, str):
        return doc_id
    if isinstance(doc_id, bool) or not isinstance(doc_id, int) or doc_id < 0:
        raise ValueError(f"Document id must be a non-negative integer or a string, got {doc_id!r}")
    return doc_id


def id_list(ids: DocId | Iterable[DocId]) -> list[DocId]:
    if isinstance(ids, (int, str)):
        return [validate_doc_id(ids)]
    return [validate_doc_id(i) for i in ids]


def json_batches(docs: Doc | Iterable[Doc]) -> Iterator[str]:
    """Yield JSON arrays small enough for one request. Dates and other objects become strings."""
    parts: list[str] = []
    size = 0
    for doc in [docs] if isinstance(docs, Mapping) else docs:
        text = json.dumps(doc, default=str, separators=(",", ":"))
        if parts and (len(parts) >= _MAX_BATCH_DOCS or size + len(text) > _MAX_BATCH_BYTES):
            yield f"[{','.join(parts)}]"
            parts, size = [], 0
        parts.append(text)
        size += len(text) + 1
    if parts:
        yield f"[{','.join(parts)}]"

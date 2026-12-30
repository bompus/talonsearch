"""Input handling shared by the HTTP and native clients."""

from __future__ import annotations

import json
from array import array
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


def ids_request(
    query: str | Mapping[str, Any],
    filter: dict[str, Any] | None,
    exclude_terms: list[str] | None,
    weights: dict[str, float] | None,
    allow_typos: bool,
    strict_syntax: bool,
    default_operator: str | None,
    prefix_last_term: bool,
    include_private: bool,
    limit: int | None,
    search_timeout_ms: int | None,
    include_scores: bool = False,
    typed_words_first: bool | None = None,
) -> str:
    """The JSON that asks for the IDs of all documents that a search matches."""
    request = {
        **({"q": query} if isinstance(query, str) else {"query": dict(query)}),
        "filter": filter,
        "exclude_terms": exclude_terms,
        "weights": weights,
        "allow_typos": allow_typos,
        "strict_syntax": strict_syntax,
        "default_operator": default_operator,
        "prefix_last_term": prefix_last_term or None,
        "include_private": include_private or None,
        "include_scores": include_scores or None,
        "typed_words_first": typed_words_first,
        "limit": limit,
        "search_timeout_ms": search_timeout_ms,
    }
    given = {k: v for k, v in request.items() if v is not None}
    return json.dumps(given, default=str, separators=(",", ":"))


def names_of(indexes: Iterable[str]) -> list[str]:
    """The names of several indexes. One text would be taken for a list of its letters."""
    if isinstance(indexes, str):
        raise TypeError(f"`indexes` must be a list of names, not {indexes!r}")
    return list(indexes)


def several_request(
    query: str | Mapping[str, Any], options: Mapping[str, Any]
) -> dict[str, Any]:
    """What a search of several indexes asks for. Its options are those of a search in one."""
    search = {"q": query} if isinstance(query, str) else {"query": dict(query)}
    return {**search, **{k: v for k, v in options.items() if v is not None}}


def read_ids(packed: bytes | memoryview) -> dict[str, Any]:
    """Read what the engine packs: the length of a JSON head, the head, then 8 bytes for each ID.

    Text IDs are in the head. Numbers become an ``array`` in the byte order of this machine, which is low
    byte first wherever the engine runs.
    """
    packed = memoryview(packed)
    start = 8 + int.from_bytes(packed[:8], "little")
    found = json.loads(bytes(packed[8:start]))
    if "ids" not in found and found.get("ok") is not False:
        found["ids"] = array("Q")
        found["ids"].frombytes(packed[start:])
    return found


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

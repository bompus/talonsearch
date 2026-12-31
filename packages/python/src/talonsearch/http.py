"""Zero-dependency persistent HTTP/1.1 client for talonsearchd over TCP or Unix sockets."""

from __future__ import annotations

from array import array
import http.client
import itertools
import json
import re
import socket
import threading
import urllib.parse
from collections.abc import Iterable, Mapping
from typing import Any

from ._batch import (
    Doc,
    DocId,
    id_list,
    ids_request,
    json_batches,
    names_of,
    read_ids,
    several_request,
    validate_doc_id,
)


# Not only its end, as an index or a document can be called `search`.
_READ_ROUTE = re.compile(r"(/indexes/[^/]+)?/(search|msearch|complete|ids)")

# The most that the server takes in one `documents/get`.
_MAX_GET_DOCS = 1000
# The most searches that the server takes in one `msearch`.
_MAX_MSEARCH_BATCH = 128


class TalonHttpError(RuntimeError):
    """Typed HTTP error raised by TalonHttpClient on non-2xx responses."""

    def __init__(self, status: int, code: str, body: str, message: str) -> None:
        super().__init__(message)
        self.status = status
        self.code = code
        self.body = body


class _UnixHTTPConnection(http.client.HTTPConnection):
    def __init__(self, socket_path: str, timeout: float) -> None:
        super().__init__("localhost", timeout=timeout)
        self._socket_path = socket_path

    def connect(self) -> None:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self._socket_path)
        self.sock = sock


class TalonHttpClient:
    """Persistent keep-alive HTTP/1.1 client for `talonsearchd` (TCP or Unix domain socket)."""

    def __init__(
        self,
        base_url: str = "http://127.0.0.1:7700",
        *,
        unix_socket: str | None = None,
        timeout: float = 10.0,
        headers: dict[str, str] | None = None,
    ) -> None:
        parsed = urllib.parse.urlsplit(base_url.rstrip("/"))
        self._scheme = parsed.scheme or "http"
        self._host = parsed.hostname or "127.0.0.1"
        self._port = parsed.port or (443 if self._scheme == "https" else 80)
        self._prefix = parsed.path.rstrip("/")
        self._unix_socket = unix_socket
        self._timeout = max(0.001, float(timeout))
        self._headers = dict(headers) if headers else {}
        self._lock = threading.Lock()
        self._conn: http.client.HTTPConnection | None = None

    def __enter__(self) -> TalonHttpClient:
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()

    def close(self) -> None:
        with self._lock:
            self._close_unlocked()

    def _close_unlocked(self) -> None:
        if self._conn is not None:
            try:
                self._conn.close()
            finally:
                self._conn = None

    def health(self) -> dict[str, Any]:
        return self._request_json("GET", "/health")

    def list_indexes(self) -> list[str]:
        return self._request_json("GET", "/indexes")

    def create_index(
        self,
        name: str,
        *,
        schema: dict[str, Any] | None = None,
        jsonl_path: str | None = None,
        threads: int | None = None,
    ) -> dict[str, Any]:
        body: dict[str, Any] = {}
        if schema is not None:
            body["schema"] = schema
        if jsonl_path is not None:
            body["jsonl_path"] = jsonl_path
        if threads is not None:
            body["threads"] = max(1, int(threads))
        return self._request_json("POST", f"/indexes/{urllib.parse.quote(name, safe='')}", body)

    def delete_index(self, name: str) -> dict[str, Any]:
        return self._request_json("DELETE", f"/indexes/{urllib.parse.quote(name, safe='')}")

    def list_aliases(self) -> dict[str, str]:
        return self._request_json("GET", "/aliases")["aliases"]

    def set_alias(self, alias: str, index: str) -> dict[str, Any]:
        return self._request_json(
            "PUT", f"/aliases/{urllib.parse.quote(alias, safe='')}", {"index": index}
        )

    def delete_alias(self, alias: str) -> dict[str, Any]:
        return self._request_json("DELETE", f"/aliases/{urllib.parse.quote(alias, safe='')}")

    def stats(self, name: str) -> dict[str, Any]:
        return self._request_json("GET", f"/indexes/{urllib.parse.quote(name, safe='')}/stats")

    def search(
        self,
        index: str,
        query: str,
        *,
        limit: int | None = None,
        offset: int | None = None,
        filter: dict[str, Any] | None = None,
        exclude_terms: list[str] | None = None,
        weights: dict[str, float] | None = None,
        need_exact_total: bool | None = None,
        facets: list[str | dict[str, Any]] | None = None,
        sort: str | list[str] | None = None,
        after: list[Any] | None = None,
        group_by: str | dict[str, Any] | None = None,
        enable_proximity_boost: bool | None = None,
        highlight: bool | None = None,
        include_docs: bool | None = None,
        highlight_pre: str | None = None,
        highlight_post: str | None = None,
        highlight_escape_html: bool | None = None,
        snippet_chars: int | None = None,
        explain: bool | None = None,
        profile: bool | None = None,
        allow_typos: bool | None = None,
        typed_words_first: bool | None = None,
        suggest_spelling: bool | None = None,
        strict_syntax: bool | None = None,
        default_operator: str | None = None,
        prefix_last_term: bool | None = None,
        include_private: bool | None = None,
        search_timeout_ms: int | None = None,
    ) -> dict[str, Any]:
        """Search as text.

        ``facets`` counts the values of a ``filter``, ``number`` or ``date``: ``["brand", {"field":
        "price", "buckets": [10, 50]}]``, answered in ``facets``. ``sort`` orders the hits by them:
        ``["-price", "id"]``, with ``-`` for the largest first. A full page
        has ``next`` when ``sort`` ends with ``id``: ``after`` takes it for the page after it, which can be
        empty.
        """
        payload: dict[str, Any] = {"q": query}
        opts = {
            "limit": limit,
            "offset": offset,
            "filter": filter,
            "exclude_terms": exclude_terms,
            "weights": weights,
            "need_exact_total": need_exact_total,
            "facets": facets,
            "sort": sort,
            "after": after,
            "group_by": group_by,
            "enable_proximity_boost": enable_proximity_boost,
            "highlight": highlight,
            "include_docs": include_docs,
            "highlight_pre": highlight_pre,
            "highlight_post": highlight_post,
            "highlight_escape_html": highlight_escape_html,
            "snippet_chars": snippet_chars,
            "explain": explain,
            "profile": profile,
            "allow_typos": allow_typos,
            "typed_words_first": typed_words_first,
            "suggest_spelling": suggest_spelling,
            "strict_syntax": strict_syntax,
            "default_operator": default_operator,
            "prefix_last_term": prefix_last_term,
            "include_private": include_private,
            "search_timeout_ms": search_timeout_ms,
        }
        for k, v in opts.items():
            if v is not None:
                payload[k] = v
        return self._request_json(
            "POST", f"/indexes/{urllib.parse.quote(index, safe='')}/search", payload
        )

    def search_structured(self, index: str, request: dict[str, Any]) -> dict[str, Any]:
        """Run a search given as a dict. The one of the native index says what it can have."""
        return self._request_json(
            "POST", f"/indexes/{urllib.parse.quote(index, safe='')}/search", request
        )

    def msearch(self, index: str, requests: list[dict[str, Any]]) -> dict[str, Any]:
        return self._request_json(
            "POST",
            f"/indexes/{urllib.parse.quote(index, safe='')}/msearch",
            {"requests": list(requests)},
        )

    def msearch_indexes(self, requests: Iterable[Mapping[str, Any]]) -> dict[str, Any]:
        """Run up to 128 independent searches across different indexes in one HTTP round-trip.

        Each item names its own ``"index"`` alongside normal search fields (``"q"`` or ``"query"``,
        ``"filter"``, ``"facets"``, ``"sort"``, ``"limit"``, ``"include_private"``, etc.).
        """
        items = [
            dict(r) if isinstance(r, Mapping) else r
            for r in itertools.islice(requests, _MAX_MSEARCH_BATCH + 1)
        ]
        return self._request_json("POST", "/msearch", {"requests": items})

    def complete(
        self,
        index: str,
        query: str,
        *,
        limit: int | None = None,
        filter: dict[str, Any] | None = None,
        include_private: bool | None = None,
        search_timeout_ms: int | None = None,
    ) -> list[str]:
        """Complete the last word of a search while someone types it.

        Returns whole searches, the best first: 5, or up to 20 with ``limit``.
        """
        payload = {
            "q": query,
            "limit": limit,
            "filter": filter,
            "include_private": include_private,
            "search_timeout_ms": search_timeout_ms,
        }
        payload = {k: v for k, v in payload.items() if v is not None}
        return self._request_json("POST", self._index_route(index, "complete"), payload)["completions"]

    def search_indexes(
        self, indexes: Iterable[str], query: str | Mapping[str, Any], **options: Any
    ) -> dict[str, Any]:
        """Search several indexes as if they were one, for example one for each year.

        ``query`` is a search as text, or a structured one as a dict. The options are those of
        ``search``, and a filter holds in every index. Each hit says which ``index`` it is from.
        """
        body = {"indexes": names_of(indexes), **several_request(query, options)}
        return self._request_json("POST", "/search", body)

    def complete_indexes(
        self,
        indexes: Iterable[str],
        query: str,
        *,
        limit: int | None = None,
        filter: dict[str, Any] | None = None,
        include_private: bool | None = None,
        search_timeout_ms: int | None = None,
    ) -> list[str]:
        """Complete the last word of a search from several indexes. See ``complete``."""
        options = {
            "limit": limit,
            "filter": filter,
            "include_private": include_private,
            "search_timeout_ms": search_timeout_ms,
        }
        request = several_request(query, options)
        body = {"indexes": names_of(indexes), **request}
        return self._request_json("POST", "/complete", body)["completions"]

    def search_ids(
        self,
        index: str,
        query: str | Mapping[str, Any],
        *,
        filter: dict[str, Any] | None = None,
        exclude_terms: list[str] | None = None,
        weights: dict[str, float] | None = None,
        allow_typos: bool = False,
        strict_syntax: bool = False,
        default_operator: str | None = None,
        prefix_last_term: bool = False,
        include_private: bool = False,
        include_scores: bool = False,
        typed_words_first: bool | None = None,
        limit: int | None = None,
        search_timeout_ms: int | None = None,
    ) -> dict[str, Any]:
        """Find the IDs of all documents that a search matches.

        For a database that filters, sorts and pages them itself. ``query`` is a search as text, or a
        structured one as a dict. Returns ``{"ids": ..., "total_hits": n}``: an ``array`` of numbers in
        rising order, or a list of text IDs. With ``include_scores=True``, returns ranked ``ids`` and
        parallel ``scores`` in descending relevance order.
        """
        request = ids_request(
            query,
            filter,
            exclude_terms,
            weights,
            allow_typos,
            strict_syntax,
            default_operator,
            prefix_last_term,
            include_private,
            limit,
            search_timeout_ms,
            include_scores=include_scores,
            typed_words_first=typed_words_first,
        )
        route = self._index_route(index, "ids")
        content_type, id_type, payload = self._send_response(
            "POST", route, request, "application/octet-stream"
        )
        # Text IDs and scored IDs come as JSON; unscored numeric IDs come packed.
        if content_type == "application/octet-stream":
            return read_ids(payload)
        found = json.loads(payload)
        raw_ids = found.get("ids")
        if isinstance(raw_ids, list) and (
            id_type == "number" or (raw_ids and isinstance(raw_ids[0], int))
        ):
            found["ids"] = array("Q", raw_ids)
        return found

    def _index_route(self, index: str, rest: str) -> str:
        return f"/indexes/{urllib.parse.quote(index, safe='')}/{rest}"

    def upsert(self, index: str, docs: Doc | Iterable[Doc]) -> int:
        """Add or replace documents: one dict, a list, or any iterable. Returns how many.

        Large inputs are sent in batches, so an error partway leaves earlier batches written.
        """
        route = self._index_route(index, "documents")
        return sum(self._request_raw("POST", route, b)["count"] for b in json_batches(docs))

    def update(
        self,
        index: str,
        id_or_docs: DocId | Doc | Iterable[Doc],
        changes: Mapping[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Change only the fields you pass: ``update(index, id, {...})`` or documents with IDs.

        Returns ``{"count": n, "missing": [...]}``; IDs that are not stored are never created.
        """
        route = self._index_route(index, "documents")
        if isinstance(id_or_docs, (int, str)):
            validate_doc_id(id_or_docs)
            if changes is None:
                raise TypeError("update(index, id, changes) needs the fields to change")
            path = f"{route}/{urllib.parse.quote(str(id_or_docs), safe='')}"
            body = json.dumps(dict(changes), default=str, separators=(",", ":"))
            try:
                return {"count": self._request_raw("PATCH", path, body)["count"], "missing": []}
            except TalonHttpError as exc:
                if exc.code == "document_not_found":
                    return {"count": 0, "missing": [id_or_docs]}
                raise
        out: dict[str, Any] = {"count": 0, "missing": []}
        for batch in json_batches(id_or_docs):
            res = self._request_raw("PATCH", route, batch)
            out["count"] += res["count"]
            out["missing"] += res["missing"]
        return out

    def sync(
        self,
        index: str,
        docs: Iterable[Doc],
        *,
        filter: dict[str, Any] | None = None,
        allow_empty: bool = False,
    ) -> dict[str, int]:
        """Make the index match ``docs`` exactly: write what changed, delete what is missing.

        Nothing is deleted unless every document arrives, and an empty input is refused unless
        ``allow_empty``. ``filter`` limits which documents may be deleted. Returns
        ``{"written": n, "unchanged": n, "deleted": n}``.
        """
        body = {} if filter is None else {"filter": filter}
        started = self._request_json("POST", self._index_route(index, "sync"), body)
        route = self._index_route(index, f"sync/{started['sync_id']}")
        try:
            for batch in json_batches(docs):
                self._request_raw("POST", route, batch)
            res = self._request_json("POST", f"{route}/commit", {"allow_empty": allow_empty})
        except BaseException:
            try:
                self._request_json("DELETE", route)
            except Exception:  # noqa: BLE001 - the original error matters more
                pass
            raise
        return {k: res[k] for k in ("written", "unchanged", "deleted")}

    def get_doc(self, index: str, doc_id: DocId) -> dict[str, Any] | None:
        path = urllib.parse.quote(str(validate_doc_id(doc_id)), safe="")
        try:
            return self._request_json("GET", self._index_route(index, f"documents/{path}"))
        except TalonHttpError as exc:
            if exc.status == 404 and exc.code == "document_not_found":
                return None
            raise

    def get_docs(self, index: str, ids: Iterable[DocId]) -> list[dict[str, Any] | None]:
        """One entry for each ID, in the same order, and None where there is no document.

        Asks for more than 1,000 documents, or for very large ones, in several requests.
        """
        listed = id_list(ids)
        docs: list[dict[str, Any] | None] = []
        for at in range(0, max(len(listed), 1), _MAX_GET_DOCS):
            docs += self._get_some_docs(index, listed[at : at + _MAX_GET_DOCS])
        return docs

    def _get_some_docs(self, index: str, ids: list[DocId]) -> list[dict[str, Any] | None]:
        route = self._index_route(index, "documents/get")
        try:
            return self._request_json("POST", route, {"ids": ids})["docs"]
        except TalonHttpError as exc:
            if len(ids) < 2 or exc.code != "answer_too_large":
                raise
        half = len(ids) // 2
        return self._get_some_docs(index, ids[:half]) + self._get_some_docs(index, ids[half:])

    def delete(self, index: str, ids: DocId | Iterable[DocId]) -> int:
        """Delete one document or many. IDs that are not stored are ignored."""
        body = {"ids": id_list(ids)}
        return self._request_json("DELETE", self._index_route(index, "documents"), body)["count"]

    def persist(self, index: str) -> None:
        """Wait until every write that finished before the call survives a power loss."""
        self._request_json("POST", self._index_route(index, "persist"), {})

    def flush(self, index: str, *, threads: int | None = None) -> dict[str, Any]:
        body = {"threads": max(1, int(threads))} if threads is not None else {}
        return self._request_json(
            "POST", f"/indexes/{urllib.parse.quote(index, safe='')}/flush", body
        )

    def compact(self, index: str, *, threads: int | None = None) -> dict[str, Any]:
        body = {"threads": max(1, int(threads))} if threads is not None else {}
        return self._request_json(
            "POST", f"/indexes/{urllib.parse.quote(index, safe='')}/compact", body
        )

    def _get_conn(self) -> http.client.HTTPConnection:
        if self._conn is None:
            if self._unix_socket is not None:
                self._conn = _UnixHTTPConnection(self._unix_socket, self._timeout)
            elif self._scheme == "https":
                self._conn = http.client.HTTPSConnection(
                    self._host, self._port, timeout=self._timeout
                )
            else:
                self._conn = http.client.HTTPConnection(
                    self._host, self._port, timeout=self._timeout
                )
        return self._conn

    def _request_json(self, method: str, route: str, body: Any = None) -> Any:
        text = None if body is None else json.dumps(body, default=str, separators=(",", ":"))
        return self._request_raw(method, route, text)

    def _request_raw(self, method: str, route: str, body: str | None = None) -> Any:
        _, payload = self._send(method, route, body, "application/json")
        if not payload:
            return None
        try:
            return json.loads(payload)
        except json.JSONDecodeError as exc:
            text = payload.decode("utf-8", errors="replace")
            raise RuntimeError(f"TalonSearch HTTP returned non-JSON body: {text[:200]!r}") from exc

    def _send(self, method: str, route: str, body: str | None, accept: str) -> tuple[str | None, bytes]:
        """Send a request and return the type and the bytes of a good answer."""
        content_type, _, payload = self._send_response(method, route, body, accept)
        return content_type, payload

    def _send_response(
        self, method: str, route: str, body: str | None, accept: str
    ) -> tuple[str | None, str | None, bytes]:
        """Send a request and return Content-Type, X-TalonSearch-Id-Type, and response bytes."""
        headers = {"Accept": accept, **self._headers}
        if accept != "application/json":
            # What reads the answer needs this form, so an `Accept` of the caller's own has no say.
            headers = {k: v for k, v in headers.items() if k.lower() != "accept"}
            headers["Accept"] = accept
        raw_body: bytes | None = None
        if body is not None:
            headers["Content-Type"] = "application/json"
            raw_body = body.encode("utf-8")

        target = f"{self._prefix}{route}"
        can_retry = method == "GET" or (method == "POST" and _READ_ROUTE.fullmatch(route) is not None)
        max_attempts = 2 if can_retry else 1
        last_exc: Exception | None = None
        with self._lock:
            for attempt in range(max_attempts):
                conn = self._get_conn()
                try:
                    conn.request(method, target, body=raw_body, headers=headers)
                    resp = conn.getresponse()
                    payload = resp.read()
                    status = resp.status
                    break
                except (
                    http.client.RemoteDisconnected,
                    BrokenPipeError,
                    ConnectionResetError,
                ) as exc:
                    last_exc = exc
                    self._close_unlocked()
                    if attempt == max_attempts - 1:
                        raise
                except BaseException:
                    # Refused, too slow or interrupted. A connection with an unread answer takes no
                    # further request, so the next one needs a new connection.
                    self._close_unlocked()
                    raise
            else:  # pragma: no cover
                raise RuntimeError("unreachable") from last_exc

        if 200 <= status < 300:
            return resp.getheader("Content-Type"), resp.getheader("X-TalonSearch-Id-Type"), payload
        text = payload.decode("utf-8", errors="replace")
        try:
            parsed = json.loads(payload)
        except json.JSONDecodeError:
            parsed = None
        found = parsed if isinstance(parsed, dict) else {}
        code = found["code"] if isinstance(found.get("code"), str) else f"http_{status}"
        err_msg = found["error"] if isinstance(found.get("error"), str) else text[:1000]
        raise TalonHttpError(status, code, text, f"TalonSearch HTTP {status} ({code}): {err_msg}")

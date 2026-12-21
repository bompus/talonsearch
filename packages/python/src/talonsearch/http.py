"""Zero-dependency persistent HTTP/1.1 client for talonsearchd over TCP or Unix sockets."""

from __future__ import annotations

import http.client
import json
import socket
import threading
import urllib.parse
from typing import Any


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


def _validate_doc_id(doc_id: int) -> int:
    if isinstance(doc_id, bool) or not isinstance(doc_id, int) or doc_id < 0:
        raise ValueError(f"Document id must be a non-negative integer, got {doc_id!r}")
    return doc_id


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
        field_weights: dict[str, float] | None = None,
        sort_by: str | None = None,
        need_exact_total: bool | None = None,
        need_facets: bool | None = None,
        enable_proximity_boost: bool | None = None,
        highlight_body: bool | None = None,
        include_docs: bool | None = None,
        highlight_pre: str | None = None,
        highlight_post: str | None = None,
        snippet_chars: int | None = None,
        explain: bool | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"q": query}
        opts = {
            "limit": limit,
            "offset": offset,
            "filter": filter,
            "exclude_terms": exclude_terms,
            "field_weights": field_weights,
            "sort_by": sort_by,
            "need_exact_total": need_exact_total,
            "need_facets": need_facets,
            "enable_proximity_boost": enable_proximity_boost,
            "highlight_body": highlight_body,
            "include_docs": include_docs,
            "highlight_pre": highlight_pre,
            "highlight_post": highlight_post,
            "snippet_chars": snippet_chars,
            "explain": explain,
        }
        for k, v in opts.items():
            if v is not None:
                payload[k] = v
        return self._request_json(
            "POST", f"/indexes/{urllib.parse.quote(index, safe='')}/search", payload
        )

    def search_structured(self, index: str, request: dict[str, Any]) -> dict[str, Any]:
        return self._request_json(
            "POST", f"/indexes/{urllib.parse.quote(index, safe='')}/search", request
        )

    def msearch(self, index: str, requests: list[dict[str, Any]]) -> dict[str, Any]:
        return self._request_json(
            "POST",
            f"/indexes/{urllib.parse.quote(index, safe='')}/msearch",
            {"requests": list(requests)},
        )

    def upsert(self, index: str, docs: dict[str, Any] | list[dict[str, Any]]) -> dict[str, Any]:
        return self._request_json(
            "POST", f"/indexes/{urllib.parse.quote(index, safe='')}/documents", docs
        )

    def ingest_segment(
        self, index: str, docs: list[dict[str, Any]], *, threads: int | None = None
    ) -> dict[str, Any]:
        qs = "mode=segment" + (f"&threads={max(1, int(threads))}" if threads is not None else "")
        return self._request_json(
            "POST", f"/indexes/{urllib.parse.quote(index, safe='')}/documents?{qs}", list(docs)
        )

    def get_doc(self, index: str, doc_id: int) -> dict[str, Any] | None:
        _validate_doc_id(doc_id)
        try:
            return self._request_json(
                "GET", f"/indexes/{urllib.parse.quote(index, safe='')}/documents/{doc_id}"
            )
        except TalonHttpError as exc:
            if exc.status == 404 and exc.code == "document_not_found":
                return None
            raise

    def get_docs(self, index: str, ids: list[int]) -> list[dict[str, Any] | None]:
        clean = [_validate_doc_id(i) for i in ids]
        resp = self._request_json(
            "POST",
            f"/indexes/{urllib.parse.quote(index, safe='')}/documents/get",
            {"ids": clean},
        )
        return resp["docs"]

    def delete(self, index: str, doc_id: int) -> dict[str, Any]:
        _validate_doc_id(doc_id)
        return self._request_json(
            "DELETE", f"/indexes/{urllib.parse.quote(index, safe='')}/documents/{doc_id}"
        )

    def delete_batch(self, index: str, ids: list[int]) -> dict[str, Any]:
        clean = [_validate_doc_id(i) for i in ids]
        return self._request_json(
            "DELETE",
            f"/indexes/{urllib.parse.quote(index, safe='')}/documents",
            {"ids": clean},
        )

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
        headers = {"Accept": "application/json", **self._headers}
        raw_body: bytes | None = None
        if body is not None:
            headers["Content-Type"] = "application/json"
            raw_body = json.dumps(body, separators=(",", ":")).encode("utf-8")

        target = f"{self._prefix}{route}"
        can_retry = method == "GET" or route.endswith("/search") or route.endswith("/msearch")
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
            else:  # pragma: no cover
                raise RuntimeError("unreachable") from last_exc

        text = payload.decode("utf-8", errors="replace")
        parsed: Any = None
        if payload:
            try:
                parsed = json.loads(payload)
            except json.JSONDecodeError as exc:
                if 200 <= status < 300:
                    raise RuntimeError(
                        f"TalonSearch HTTP {status} returned non-JSON body: {text[:200]!r}"
                    ) from exc
                parsed = None

        if status < 200 or status >= 300:
            code = (
                parsed["code"]
                if isinstance(parsed, dict) and isinstance(parsed.get("code"), str)
                else f"http_{status}"
            )
            err_msg = (
                parsed["error"]
                if isinstance(parsed, dict) and isinstance(parsed.get("error"), str)
                else text[:1000]
            )
            raise TalonHttpError(status, code, text, f"TalonSearch HTTP {status} ({code}): {err_msg}")
        return parsed

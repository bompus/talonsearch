"""Zero-dependency in-process & zero-IPC `state.shm` native client powered by stdlib `ctypes`."""

from __future__ import annotations

import ctypes
import json
import os
import sys
import threading
from pathlib import Path
from typing import Any

_FAST_MAX_LIMIT = 256
_FLAG_EXACT_TOTAL = 1
_FLAG_PROXIMITY = 2
_FLAG_HAS_TENANT = 4
_FLAG_HAS_YEAR_MIN = 8
_FLAG_HAS_YEAR_MAX = 16
_ALLOWED_FILTER_KEYS = frozenset(
    {
        "tenant_id",
        "tenant_ids",
        "status",
        "statuses",
        "exclude_statuses",
        "category",
        "categories",
        "exclude_categories",
        "year_min",
        "year_max",
    }
)
_EXTENDED_FILTER_KEYS = frozenset(
    {"tenant_ids", "statuses", "exclude_statuses", "categories", "exclude_categories"}
)

_LIB_CACHE: dict[str, ctypes.CDLL] = {}


def _resolve_library_path(explicit_path: str | None) -> str:
    if explicit_path:
        return explicit_path
    env = os.environ.get("TALONSEARCH_LIB_PATH")
    if env and os.path.isfile(env):
        return env
    if sys.platform == "darwin":
        filename = "libtalonsearch_ffi.dylib"
    elif sys.platform == "win32":
        filename = "talonsearch_ffi.dll"
    else:
        filename = "libtalonsearch_ffi.so"

    parents = Path(__file__).resolve().parents
    candidates: list[Path] = []
    if len(parents) > 4:
        repo_root = parents[4]
        candidates.extend(
            (
                repo_root / "target" / "release" / filename,
                repo_root / "target" / "debug" / filename,
            )
        )
    candidates.extend(
        (
            Path.home() / ".local" / "lib" / filename,
            Path("/usr/local/lib") / filename,
            Path("/usr/lib") / filename,
        )
    )
    for candidate in candidates:
        if candidate.is_file():
            return str(candidate)
    return filename


def _load_library(explicit_path: str | None) -> ctypes.CDLL:
    resolved = _resolve_library_path(explicit_path)
    lib = _LIB_CACHE.get(resolved)
    if lib is not None:
        return lib
    try:
        lib = ctypes.CDLL(resolved)
    except OSError as exc:
        raise OSError(
            f"Could not load TalonSearch native library '{resolved}': {exc}. "
            "Set TALONSEARCH_LIB_PATH or pass lib_path to libtalonsearch_ffi.{so,dylib,dll}."
        ) from exc

    c_char_p = ctypes.c_char_p
    c_void_p = ctypes.c_void_p
    c_u32 = ctypes.c_uint32
    c_u64_p = ctypes.POINTER(ctypes.c_uint64)
    c_f32_p = ctypes.POINTER(ctypes.c_float)

    lib.talon_create_empty.argtypes = [c_char_p, c_char_p]
    lib.talon_create_empty.restype = c_void_p

    lib.talon_open_or_create.argtypes = [c_char_p, c_char_p]
    lib.talon_open_or_create.restype = c_void_p

    lib.talon_build_and_open.argtypes = [c_char_p, c_char_p, c_char_p, c_u32]
    lib.talon_build_and_open.restype = c_void_p

    lib.talon_open.argtypes = [c_char_p]
    lib.talon_open.restype = c_void_p

    lib.talon_open_read_only_live.argtypes = [c_char_p]
    lib.talon_open_read_only_live.restype = c_void_p

    lib.talon_search_fast.argtypes = [
        c_void_p,
        c_char_p,
        c_u32,
        c_u32,
        c_u32,
        c_u32,
        c_u32,
        c_char_p,
        c_char_p,
        c_u64_p,
        c_f32_p,
        c_u64_p,
    ]
    lib.talon_search_fast.restype = c_u32

    # Keep raw pointer (c_void_p) so talon_free_str always receives the exact heap pointer.
    lib.talon_exec_json.argtypes = [c_void_p, c_char_p]
    lib.talon_exec_json.restype = c_void_p

    lib.talon_free_str.argtypes = [c_void_p]
    lib.talon_free_str.restype = None

    lib.talon_close.argtypes = [c_void_p]
    lib.talon_close.restype = None

    lib.talon_last_error.argtypes = []
    lib.talon_last_error.restype = c_char_p

    lib.talon_version.argtypes = []
    lib.talon_version.restype = c_char_p

    _LIB_CACHE[resolved] = lib
    return lib


def _validate_u32(name: str, val: Any) -> int:
    if isinstance(val, bool) or not isinstance(val, int) or val < 0 or val > 0xFFFF_FFFF:
        raise ValueError(f"filter.{name} must be an integer in [0, 4294967295], got {val!r}")
    return val


def _validate_doc_id(doc_id: int) -> int:
    if isinstance(doc_id, bool) or not isinstance(doc_id, int) or doc_id < 0:
        raise ValueError(f"Document id must be a non-negative integer, got {doc_id!r}")
    return doc_id


class TalonNativeIndex:
    """In-process & zero-IPC shared-memory (`open_read_only_live`) index via `libtalonsearch_ffi`."""

    def __init__(self, lib: ctypes.CDLL, handle: int) -> None:
        self._lib = lib
        self._handle: int | None = handle
        self._lock = threading.RLock()
        self._fast_ids = (ctypes.c_uint64 * _FAST_MAX_LIMIT)()
        self._fast_scores = (ctypes.c_float * _FAST_MAX_LIMIT)()
        self._fast_total = ctypes.c_uint64(0)

    def __copy__(self) -> TalonNativeIndex:
        raise TypeError("TalonNativeIndex cannot be copied")

    def __deepcopy__(self, _memo: Any) -> TalonNativeIndex:
        raise TypeError("TalonNativeIndex cannot be deep-copied")

    @classmethod
    def version(cls, lib_path: str | None = None) -> str:
        """Return the embedded native library build version (`"<semver>+<git_sha>"`)."""
        lib = _load_library(lib_path)
        raw = lib.talon_version()
        return raw.decode("utf-8", errors="replace") if raw else "unknown"

    def __enter__(self) -> TalonNativeIndex:
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()

    def __del__(self) -> None:
        self.close()

    @classmethod
    def create_empty(
        cls,
        index_dir: str | os.PathLike[str],
        *,
        schema: dict[str, Any] | None = None,
        lib_path: str | None = None,
    ) -> TalonNativeIndex:
        lib = _load_library(lib_path)
        schema_b = json.dumps(schema).encode("utf-8") if schema is not None else None
        h = lib.talon_create_empty(os.fspath(index_dir).encode("utf-8"), schema_b)
        return cls._from_handle(lib, h, f"create_empty({index_dir!r})")

    @classmethod
    def open_or_create(
        cls,
        index_dir: str | os.PathLike[str],
        *,
        schema: dict[str, Any] | None = None,
        lib_path: str | None = None,
    ) -> TalonNativeIndex:
        lib = _load_library(lib_path)
        schema_b = json.dumps(schema).encode("utf-8") if schema is not None else None
        h = lib.talon_open_or_create(os.fspath(index_dir).encode("utf-8"), schema_b)
        return cls._from_handle(lib, h, f"open_or_create({index_dir!r})")

    @classmethod
    def build_and_open(
        cls,
        jsonl_path: str | os.PathLike[str],
        index_dir: str | os.PathLike[str],
        *,
        schema: dict[str, Any] | None = None,
        threads: int = 0,
        lib_path: str | None = None,
    ) -> TalonNativeIndex:
        lib = _load_library(lib_path)
        schema_b = json.dumps(schema).encode("utf-8") if schema is not None else None
        h = lib.talon_build_and_open(
            os.fspath(jsonl_path).encode("utf-8"),
            os.fspath(index_dir).encode("utf-8"),
            schema_b,
            max(0, int(threads)),
        )
        return cls._from_handle(lib, h, f"build_and_open({jsonl_path!r})")

    @classmethod
    def open(
        cls, index_dir: str | os.PathLike[str], *, lib_path: str | None = None
    ) -> TalonNativeIndex:
        lib = _load_library(lib_path)
        h = lib.talon_open(os.fspath(index_dir).encode("utf-8"))
        return cls._from_handle(lib, h, f"open({index_dir!r})")

    @classmethod
    def open_read_only_live(
        cls, index_dir: str | os.PathLike[str], *, lib_path: str | None = None
    ) -> TalonNativeIndex:
        lib = _load_library(lib_path)
        h = lib.talon_open_read_only_live(os.fspath(index_dir).encode("utf-8"))
        return cls._from_handle(lib, h, f"open_read_only_live({index_dir!r})")

    def close(self) -> None:
        lock = getattr(self, "_lock", None)
        if lock is None:
            return
        with lock:
            h = getattr(self, "_handle", None)
            if h:
                self._handle = None
                self._lib.talon_close(h)

    def search(
        self,
        query: str,
        *,
        limit: int = 20,
        offset: int = 0,
        filter: dict[str, Any] | None = None,
        exclude_terms: list[str] | None = None,
        field_weights: dict[str, float] | None = None,
        sort_by: str | None = None,
        need_exact_total: bool = False,
        need_facets: bool = False,
        enable_proximity_boost: bool = True,
        highlight_body: bool = False,
        include_docs: bool = False,
        highlight_pre: str | None = None,
        highlight_post: str | None = None,
        snippet_chars: int | None = None,
        explain: bool = False,
    ) -> dict[str, Any]:
        h = self._require_handle()
        lim = max(1, int(limit))
        off = max(0, int(offset))
        flt = filter or {}
        unknown_keys = set(flt.keys()) - _ALLOWED_FILTER_KEYS
        if unknown_keys:
            raise ValueError(f"Unknown filter keys: {sorted(unknown_keys)}")

        has_extended_filter = bool(set(flt.keys()) & _EXTENDED_FILTER_KEYS)
        if (
            lim <= _FAST_MAX_LIMIT
            and off == 0
            and not need_facets
            and not highlight_body
            and not include_docs
            and not explain
            and not exclude_terms
            and field_weights is None
            and (sort_by is None or sort_by == "relevance")
            and highlight_pre is None
            and highlight_post is None
            and snippet_chars is None
            and not has_extended_filter
        ):
            has_tenant = flt.get("tenant_id") is not None
            has_year_min = flt.get("year_min") is not None
            has_year_max = flt.get("year_max") is not None
            flags = (
                (_FLAG_EXACT_TOTAL if need_exact_total else 0)
                | (_FLAG_PROXIMITY if enable_proximity_boost else 0)
                | (_FLAG_HAS_TENANT if has_tenant else 0)
                | (_FLAG_HAS_YEAR_MIN if has_year_min else 0)
                | (_FLAG_HAS_YEAR_MAX if has_year_max else 0)
            )
            tenant_id = _validate_u32("tenant_id", flt["tenant_id"]) if has_tenant else 0
            year_min = _validate_u32("year_min", flt["year_min"]) if has_year_min else 0
            year_max = _validate_u32("year_max", flt["year_max"]) if has_year_max else 0
            st = flt.get("status")
            cat = flt.get("category")
            if st is not None and not isinstance(st, str):
                raise TypeError("filter.status must be a string")
            if cat is not None and not isinstance(cat, str):
                raise TypeError("filter.category must be a string")
            if "\x00" in query:
                raise ValueError("query must not contain NUL bytes")
            if st is not None and "\x00" in st:
                raise ValueError("filter.status must not contain NUL bytes")
            if cat is not None and "\x00" in cat:
                raise ValueError("filter.category must not contain NUL bytes")
            with self._lock:
                h = self._require_handle()
                n = self._lib.talon_search_fast(
                    h,
                    query.encode("utf-8"),
                    lim,
                    flags,
                    tenant_id,
                    year_min,
                    year_max,
                    st.encode("utf-8") if st is not None else None,
                    cat.encode("utf-8") if cat is not None else None,
                    self._fast_ids,
                    self._fast_scores,
                    ctypes.byref(self._fast_total),
                )
                if n == 0:
                    err = self._lib.talon_last_error()
                    if err:
                        raise RuntimeError(f"talon_search_fast failed: {err.decode('utf-8', errors='replace')}")
                hits = [
                    {"id": int(self._fast_ids[i]), "score": float(self._fast_scores[i])}
                    for i in range(n)
                ]
                total = int(self._fast_total.value)
            return {"hits": hits, "total_hits": total}

        cmd: dict[str, Any] = {
            "op": "search_parsed",
            "q": query,
            "limit": lim,
            "offset": off,
            "need_exact_total": need_exact_total,
            "need_facets": need_facets,
            "enable_proximity_boost": enable_proximity_boost,
            "highlight_body": highlight_body,
            "include_docs": include_docs,
            "explain": explain,
        }
        if flt:
            cmd["filter"] = flt
        if exclude_terms:
            cmd["exclude_terms"] = exclude_terms
        if field_weights is not None:
            cmd["field_weights"] = field_weights
        if sort_by is not None:
            cmd["sort_by"] = sort_by
        if highlight_pre is not None:
            cmd["highlight_pre"] = highlight_pre
        if highlight_post is not None:
            cmd["highlight_post"] = highlight_post
        if snippet_chars is not None:
            cmd["snippet_chars"] = snippet_chars
        return self._exec_json(cmd)["search"]

    def search_structured(self, request: dict[str, Any]) -> dict[str, Any]:
        return self._exec_json({"op": "search", "request": request})["search"]

    def msearch(self, requests: list[dict[str, Any]]) -> dict[str, Any]:
        results: list[dict[str, Any]] = []
        for item in requests:
            if isinstance(item.get("query"), dict):
                results.append(self.search_structured(item))
            else:
                q = str(item.get("q") or item.get("query") or "")
                opts = {k: v for k, v in item.items() if k not in ("q", "query")}
                results.append(self.search(q, **opts))
        return {"results": results}

    def upsert(self, doc: dict[str, Any]) -> None:
        self._exec_json({"op": "upsert", "doc": doc})

    def upsert_batch(self, docs: list[dict[str, Any]]) -> int:
        res = self._exec_json({"op": "upsert_batch", "docs": list(docs)})
        return int(res.get("count", len(docs)))

    def ingest_segment(self, docs: list[dict[str, Any]], *, threads: int = 0) -> dict[str, Any]:
        cmd: dict[str, Any] = {"op": "ingest_segment", "docs": list(docs)}
        if threads > 0:
            cmd["threads"] = int(threads)
        return self._exec_json(cmd)["meta"]

    def get_doc(self, doc_id: int) -> dict[str, Any] | None:
        _validate_doc_id(doc_id)
        return self._exec_json({"op": "get_doc", "id": doc_id}).get("doc")

    def get_docs(self, ids: list[int]) -> list[dict[str, Any] | None]:
        clean = [_validate_doc_id(i) for i in ids]
        return self._exec_json({"op": "get_docs", "ids": clean})["docs"]

    def delete(self, doc_id: int) -> None:
        _validate_doc_id(doc_id)
        self._exec_json({"op": "delete", "id": doc_id})

    def delete_batch(self, ids: list[int]) -> int:
        clean = [_validate_doc_id(i) for i in ids]
        res = self._exec_json({"op": "delete_batch", "ids": clean})
        return int(res.get("count", len(clean)))

    def flush(self, *, threads: int = 0) -> dict[str, Any] | None:
        cmd: dict[str, Any] = {"op": "flush_l0"}
        if threads > 0:
            cmd["threads"] = int(threads)
        return self._exec_json(cmd).get("meta")

    def compact(self, *, threads: int = 0) -> dict[str, Any]:
        cmd: dict[str, Any] = {"op": "compact"}
        if threads > 0:
            cmd["threads"] = int(threads)
        return self._exec_json(cmd)["meta"]

    def stats(self) -> dict[str, Any]:
        res = self._exec_json({"op": "stats"})
        return {
            "schema": res.get("schema"),
            "meta": res.get("meta"),
            "l0_docs": int(res.get("l0_docs", 0)),
            "segment_count": int(res.get("segment_count", 0)),
        }

    def _exec_json(self, cmd: dict[str, Any]) -> dict[str, Any]:
        payload = json.dumps(cmd, separators=(",", ":")).encode("utf-8")
        with self._lock:
            h = self._require_handle()
            ptr = self._lib.talon_exec_json(h, payload)
            if not ptr:
                err = self._lib.talon_last_error()
                msg = err.decode("utf-8", errors="replace") if err else "talon_exec_json returned null"
                raise RuntimeError(msg)
            try:
                raw = ctypes.string_at(ptr).decode("utf-8")
            finally:
                self._lib.talon_free_str(ptr)
        decoded = json.loads(raw)
        if not decoded.get("ok"):
            raise RuntimeError(decoded.get("error") or "unknown TalonSearch error")
        return decoded

    def _require_handle(self) -> int:
        if not self._handle:
            raise RuntimeError("TalonNativeIndex has been closed")
        return self._handle

    @classmethod
    def _from_handle(cls, lib: ctypes.CDLL, handle: int | None, op: str) -> TalonNativeIndex:
        if not handle:
            err = lib.talon_last_error()
            msg = err.decode("utf-8", errors="replace") if err else "unknown native error"
            raise RuntimeError(f"TalonNativeIndex.{op} failed: {msg}")
        return cls(lib, handle)

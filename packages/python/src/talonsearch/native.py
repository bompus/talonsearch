"""Zero-dependency in-process & zero-IPC `state.shm` native client powered by stdlib `ctypes`."""

from __future__ import annotations

import ctypes
import json
import os
import sys
import threading
from collections.abc import Iterable, Mapping
from pathlib import Path
from typing import Any

from ._batch import (
    Doc,
    DocId,
    id_list,
    ids_request,
    json_batches,
    read_ids,
    several_request,
    validate_doc_id,
)

_FAST_MAX_LIMIT = 256
_FLAG_EXACT_TOTAL = 1
_FLAG_PROXIMITY = 2
_FLAG_HAS_TENANT = 4
_FLAG_HAS_YEAR_MIN = 8
_FLAG_HAS_YEAR_MAX = 16
# In the bits above the flags.
_FAST_SORTS = {"relevance": 0, "id_asc": 32, "id_desc": 64, "year_desc": 96, "year_asc": 128}
_FAST_NUMBERS = frozenset({"tenant_id", "year_min", "year_max"})
_FAST_TEXTS = frozenset({"status", "category"})

_LIB_CACHE: dict[str, ctypes.CDLL] = {}


def _resolve_library_path(explicit_path: str | None) -> str:
    if explicit_path:
        return explicit_path
    env = os.environ.get("TALONSEARCH_LIB_PATH")
    if env:
        if not os.path.isfile(env):
            raise FileNotFoundError(f"TALONSEARCH_LIB_PATH names a file that does not exist: {env}")
        return env
    if sys.platform == "darwin":
        filename = "libtalonsearch_ffi.dylib"
    elif sys.platform == "win32":
        filename = "talonsearch_ffi.dll"
    else:
        filename = "libtalonsearch_ffi.so"

    # The wheel for a platform has the library in it.
    parents = Path(__file__).resolve().parents
    candidates = [parents[0] / filename]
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
            Path.home() / ".local/share/talonsearch/current/lib" / filename,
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
            "To install it, see https://github.com/bompus/talonsearch/blob/main/docs/install.md, "
            "or name it in TALONSEARCH_LIB_PATH or lib_path."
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

    lib.talon_upgrade.argtypes = [c_char_p]
    lib.talon_upgrade.restype = c_void_p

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

    lib.talon_exec_json_several.argtypes = [ctypes.POINTER(c_void_p), c_u32, c_char_p]
    lib.talon_exec_json_several.restype = c_void_p

    lib.talon_search_ids.argtypes = [c_void_p, c_char_p, c_u64_p]
    lib.talon_search_ids.restype = c_void_p

    lib.talon_free_ids.argtypes = [c_void_p, ctypes.c_uint64]
    lib.talon_free_ids.restype = None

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


def _is_fast_filter(flt: Any) -> bool:
    """Whether the binary call can say exactly this. The engine reads any other filter as JSON."""
    if not isinstance(flt, dict):
        return False
    for key, val in flt.items():
        if key in _FAST_NUMBERS:
            if type(val) is not int or not 0 <= val <= 0xFFFF_FFFF:
                return False
        elif key not in _FAST_TEXTS or type(val) is not str or "\x00" in val:
            return False
    return True


def _take_answer(lib: ctypes.CDLL, ptr: int | None) -> dict[str, Any]:
    if not ptr:
        err = lib.talon_last_error() or b"the native library returned nothing"
        raise RuntimeError(err.decode("utf-8", errors="replace"))
    try:
        raw = ctypes.string_at(ptr).decode("utf-8")
    finally:
        lib.talon_free_str(ptr)
    decoded = json.loads(raw)
    if not decoded.get("ok"):
        raise RuntimeError(decoded.get("error") or "unknown TalonSearch error")
    return decoded


class TalonNativeIndex:
    """In-process & zero-IPC shared-memory (`open_read_only_live`) index via `libtalonsearch_ffi`."""

    def __init__(self, lib: ctypes.CDLL, handle: int) -> None:
        self._lib = lib
        self._handle: int | None = handle
        self._lock = threading.RLock()
        self._fast_ids = (ctypes.c_uint64 * _FAST_MAX_LIMIT)()
        self._fast_scores = (ctypes.c_float * _FAST_MAX_LIMIT)()
        self._fast_total = ctypes.c_uint64(0)
        schema = self._exec_json({"op": "stats"}).get("schema") or {}
        self._string_ids = schema.get("id_type") == "string"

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
    def from_config(
        cls,
        name: str,
        *,
        config: str | os.PathLike[str] = "talonsearch.json",
        read_only: bool = False,
        lib_path: str | None = None,
    ) -> TalonNativeIndex:
        """Open an index described in ``talonsearch.json``, creating it if absent.

        Use ``read_only`` when a server or another process writes to it.
        """
        data = json.loads(Path(config).read_text(encoding="utf-8"))
        indexes = data.get("indexes") or {}
        if name not in indexes:
            raise KeyError(f"no index {name!r} in {config}; it has {', '.join(indexes) or 'none'}")
        data_dir = data.get("data_dir") or "talonsearch-data"
        if data_dir.startswith("$"):
            variable = data_dir.strip("${}")
            data_dir = os.environ.get(variable)
            if not data_dir:
                raise RuntimeError(f"environment variable {variable} is not set")
        index_dir = Path(config).parent / data_dir / name
        if read_only:
            return cls.open_read_only_live(index_dir, lib_path=lib_path)
        schema = {k: v for k, v in indexes[name].items() if k != "source"}
        return cls.open_or_create(index_dir, schema=schema, lib_path=lib_path)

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
    def upgrade(
        cls, index_dir: str | os.PathLike[str], *, lib_path: str | None = None
    ) -> TalonNativeIndex:
        """Open an index that an earlier version of TalonSearch may have made.

        It is built again from its own texts then, which takes about as long as adding its documents.
        Until it is whole, the old one stays as it is.
        """
        lib = _load_library(lib_path)
        h = lib.talon_upgrade(os.fspath(index_dir).encode("utf-8"))
        return cls._from_handle(lib, h, f"upgrade({index_dir!r})")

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
        facets: list[str | dict[str, Any]] | None = None,
        sort: str | list[str] | None = None,
        after: list[Any] | None = None,
        enable_proximity_boost: bool = True,
        highlight: bool = False,
        include_docs: bool = False,
        highlight_pre: str | None = None,
        highlight_post: str | None = None,
        snippet_chars: int | None = None,
        explain: bool = False,
        profile: bool = False,
        correct_typos: bool = False,
        suggest_spelling: bool = False,
        strict_syntax: bool = False,
        search_timeout_ms: int | None = None,
    ) -> dict[str, Any]:
        """Search as text.

        ``facets`` counts the values of fields in ``filters`` of the index: ``["brand", {"field": "price",
        "buckets": [10, 50]}]``, answered in ``counts``. ``sort`` orders the hits by them: ``["-price",
        "id"]``, with ``-`` for the largest first. A full page
        has ``next`` when ``sort`` ends with ``id``: ``after`` takes it for the page after it, which can be
        empty.
        """
        h = self._require_handle()
        if "\x00" in query:
            raise ValueError("query must not contain NUL bytes")
        lim = max(1, int(limit))
        off = max(0, int(offset))
        flt = {} if filter is None else filter
        fast_sort = _FAST_SORTS.get("relevance" if sort_by is None else sort_by)
        if (
            lim <= _FAST_MAX_LIMIT
            and off == 0
            and not need_facets
            and facets is None
            and sort is None
            and after is None
            and not highlight
            and not include_docs
            and not explain
            and not profile
            and not correct_typos
            and not suggest_spelling
            and not strict_syntax
            and not exclude_terms
            and field_weights is None
            and fast_sort is not None
            and highlight_pre is None
            and highlight_post is None
            and snippet_chars is None
            and search_timeout_ms is None
            # The binary call returns integer IDs.
            and not self._string_ids
            and _is_fast_filter(flt)
        ):
            has_tenant = "tenant_id" in flt
            has_year_min = "year_min" in flt
            has_year_max = "year_max" in flt
            flags = (
                fast_sort
                | (_FLAG_EXACT_TOTAL if need_exact_total else 0)
                | (_FLAG_PROXIMITY if enable_proximity_boost else 0)
                | (_FLAG_HAS_TENANT if has_tenant else 0)
                | (_FLAG_HAS_YEAR_MIN if has_year_min else 0)
                | (_FLAG_HAS_YEAR_MAX if has_year_max else 0)
            )
            tenant_id = flt.get("tenant_id", 0)
            year_min = flt.get("year_min", 0)
            year_max = flt.get("year_max", 0)
            st = flt.get("status")
            cat = flt.get("category")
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
        }
        # Only what the caller turned on, as reading each option takes time.
        flags = {
            "need_exact_total": need_exact_total,
            "need_facets": need_facets,
            "highlight": highlight,
            "include_docs": include_docs,
            "explain": explain,
            "profile": profile,
            "correct_typos": correct_typos,
            "suggest_spelling": suggest_spelling,
            "strict_syntax": strict_syntax,
        }
        cmd.update((name, value) for name, value in flags.items() if value)
        if not enable_proximity_boost:
            cmd["enable_proximity_boost"] = enable_proximity_boost
        if filter is not None:
            cmd["filter"] = flt
        if exclude_terms:
            cmd["exclude_terms"] = exclude_terms
        if field_weights is not None:
            cmd["field_weights"] = field_weights
        others = {
            "sort_by": sort_by,
            "facets": facets,
            "sort": sort,
            "after": after,
            "highlight_pre": highlight_pre,
            "highlight_post": highlight_post,
            "snippet_chars": snippet_chars,
            "search_timeout_ms": search_timeout_ms,
        }
        cmd.update((name, value) for name, value in others.items() if value is not None)
        return self._exec_json(cmd)["search"]

    def search_structured(self, request: dict[str, Any]) -> dict[str, Any]:
        """Run a search given as a dict, such as ``{"query": {"kind": "phrase", "terms": [...]}}``.

        ``{"kind": "combined", "all": [...], "any": [...], "none": [...], "prefer": [...]}`` puts
        queries of any kind together. ``docs/searching.md`` lists the kinds.
        """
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

    def complete(
        self,
        query: str,
        *,
        limit: int | None = None,
        filter: dict[str, Any] | None = None,
        search_timeout_ms: int | None = None,
    ) -> list[str]:
        """Complete the last word of a search while someone types it.

        Returns whole searches, the best first: 5, or up to 20 with ``limit``.
        """
        cmd = {
            "op": "complete",
            "q": query,
            "limit": limit,
            "filter": filter,
            "search_timeout_ms": search_timeout_ms,
        }
        return self._exec_json({k: v for k, v in cmd.items() if v is not None})["completions"]

    @staticmethod
    def search_indexes(
        indexes: Mapping[str, TalonNativeIndex], query: str | Mapping[str, Any], **options: Any
    ) -> dict[str, Any]:
        """Search several open indexes as if they were one, for example one for each year.

        ``indexes`` gives each a name, and each hit says which ``index`` it is from. ``query`` is a
        search as text, or a structured one as a dict. The options are those of ``search``, and a
        filter holds in every index.
        """
        command = {**several_request(query, options), "op": "search"}
        return TalonNativeIndex._exec_several(indexes, command)["search"]

    @staticmethod
    def complete_indexes(
        indexes: Mapping[str, TalonNativeIndex],
        query: str,
        *,
        limit: int | None = None,
        filter: dict[str, Any] | None = None,
        search_timeout_ms: int | None = None,
    ) -> list[str]:
        """Complete the last word of a search from several open indexes. See ``complete``."""
        options = {"limit": limit, "filter": filter, "search_timeout_ms": search_timeout_ms}
        request = several_request(query, options)
        return TalonNativeIndex._exec_several(indexes, {"op": "complete", **request})["completions"]

    @staticmethod
    def _exec_several(
        indexes: Mapping[str, TalonNativeIndex], command: dict[str, Any]
    ) -> dict[str, Any]:
        named = dict(indexes)
        if not named:
            raise ValueError("a search takes 1 to 64 indexes; this one names 0")
        payload = json.dumps(
            {**command, "indexes": list(named)}, default=str, separators=(",", ":")
        ).encode("utf-8")
        lib = next(iter(named.values()))._lib
        # Always in the same order, so that two searches never wait for each other.
        locks = [index._lock for index in sorted(named.values(), key=id)]
        held = []
        try:
            for lock in locks:
                lock.acquire()
                held.append(lock)
            for name, index in named.items():
                if not index._handle:
                    raise RuntimeError(f"index {name!r} has been closed")
                if index._lib is not lib:
                    raise ValueError(f"index {name!r} was opened with another native library")
            handles = (ctypes.c_void_p * len(named))(*(i._handle for i in named.values()))
            return _take_answer(lib, lib.talon_exec_json_several(handles, len(named), payload))
        finally:
            for lock in held:
                lock.release()

    def search_ids(
        self,
        query: str | Mapping[str, Any],
        *,
        filter: dict[str, Any] | None = None,
        exclude_terms: list[str] | None = None,
        field_weights: dict[str, float] | None = None,
        correct_typos: bool = False,
        strict_syntax: bool = False,
        limit: int | None = None,
        search_timeout_ms: int | None = None,
    ) -> dict[str, Any]:
        """Find the IDs of all documents that a search matches.

        For a database that filters, sorts and pages them itself. ``query`` is a search as text, or a
        structured one as a dict. Returns ``{"ids": ..., "total_hits": n}``: an ``array`` of numbers in
        rising order, or a list of text IDs. They are all there unless you set ``limit``.
        """
        request = ids_request(
            query,
            filter,
            exclude_terms,
            field_weights,
            correct_typos,
            strict_syntax,
            limit,
            search_timeout_ms,
        )
        length = ctypes.c_uint64(0)
        with self._lock:
            h = self._require_handle()
            ptr = self._lib.talon_search_ids(h, request.encode("utf-8"), ctypes.byref(length))
            if not ptr:
                err = self._lib.talon_last_error() or b"talon_search_ids returned null"
                raise RuntimeError(err.decode("utf-8", errors="replace"))
        try:
            found = read_ids(memoryview((ctypes.c_char * (length.value * 8)).from_address(ptr)).cast("B"))
        finally:
            self._lib.talon_free_ids(ptr, length)
        if found.get("ok") is False:
            raise RuntimeError(found["error"])
        return found

    def upsert(self, docs: Doc | Iterable[Doc]) -> int:
        """Add or replace documents: one dict, a list, or any iterable. Returns how many.

        Large inputs are written in batches, so an error partway leaves earlier batches written.
        """
        return sum(
            self._exec_raw(f'{{"op":"upsert","docs":{b}}}')["count"] for b in json_batches(docs)
        )

    def update(
        self,
        id_or_docs: DocId | Doc | Iterable[Doc],
        changes: Mapping[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Change only the fields you pass: ``update(id, {...})`` or documents with IDs.

        Returns ``{"count": n, "missing": [...]}``; IDs that are not stored are never created.
        """
        if isinstance(id_or_docs, (int, str)):
            validate_doc_id(id_or_docs)
            if changes is None:
                raise TypeError("update(id, changes) needs the fields to change")
            res = self._exec_json({"op": "update", "id": id_or_docs, "changes": dict(changes)})
            return {"count": res["count"], "missing": res["missing"]}
        out: dict[str, Any] = {"count": 0, "missing": []}
        for batch in json_batches(id_or_docs):
            res = self._exec_raw(f'{{"op":"update","docs":{batch}}}')
            out["count"] += res["count"]
            out["missing"] += res["missing"]
        return out

    def sync(
        self,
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
        sync_id = self._exec_json({"op": "sync_begin", "filter": {} if filter is None else filter})["sync_id"]
        try:
            for batch in json_batches(docs):
                self._exec_raw(f'{{"op":"sync_put","sync_id":"{sync_id}","docs":{batch}}}')
            return self._exec_json(
                {"op": "sync_commit", "sync_id": sync_id, "allow_empty": allow_empty}
            )["sync"]
        except BaseException:
            try:
                self._exec_json({"op": "sync_abort", "sync_id": sync_id})
            except Exception:  # noqa: BLE001 - the original error matters more
                pass
            raise

    def get_doc(self, doc_id: DocId) -> dict[str, Any] | None:
        return self._exec_json({"op": "get_doc", "id": validate_doc_id(doc_id)}).get("doc")

    def get_docs(self, ids: Iterable[DocId]) -> list[dict[str, Any] | None]:
        return self._exec_json({"op": "get_docs", "ids": id_list(ids)})["docs"]

    def delete(self, ids: DocId | Iterable[DocId]) -> int:
        """Delete one document or many. IDs that are not stored are ignored."""
        return int(self._exec_json({"op": "delete", "ids": id_list(ids)})["count"])

    def persist(self) -> None:
        """Wait until every write that finished before the call survives a power loss."""
        self._exec_json({"op": "persist"})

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
            "documents": int(res.get("documents", 0)),
            "l0_docs": int(res.get("l0_docs", 0)),
            "segment_count": int(res.get("segment_count", 0)),
        }

    def _exec_json(self, cmd: dict[str, Any]) -> dict[str, Any]:
        return self._exec_raw(json.dumps(cmd, default=str, separators=(",", ":")))

    def _exec_raw(self, cmd_json: str) -> dict[str, Any]:
        payload = cmd_json.encode("utf-8")
        with self._lock:
            h = self._require_handle()
            return _take_answer(self._lib, self._lib.talon_exec_json(h, payload))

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

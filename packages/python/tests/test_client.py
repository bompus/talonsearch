from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import itertools
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from array import array
from pathlib import Path
from types import MappingProxyType
from typing import Any
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(REPO_ROOT / "packages" / "python" / "src"))

from talonsearch import TalonHttpClient, TalonHttpError, TalonNativeIndex, native  # noqa: E402


SEVERAL = json.loads((REPO_ROOT / "conformance" / "several-indexes.json").read_text("utf-8"))
PRODUCTS = {
    "fields": {
        "uuid": "text_id",
        "name": "title",
        "summary": "text",
        "details": "text",
        "account_id": "customer",
        "state": "filter",
        "price": "number",
    }
}
MUG = {
    "uuid": "0198c7a2/7e5b+7c31",
    "name": "Enamel Mug",
    "summary": "Camping mug",
    "details": "Holds 350 ml",
    "account_id": 7,
    "state": "active",
    "price": 12.5,
}


class _HttpIndex:
    """Gives one HTTP index the native client's call shape, so both run the same assertions."""

    def __init__(self, client: TalonHttpClient, name: str) -> None:
        self._client, self._name = client, name

    def __getattr__(self, method: str):
        return lambda *a, **kw: getattr(self._client, method)(self._name, *a, **kw)


class TalonPythonClientTest(unittest.TestCase):
    def exercise_ids(self, idx) -> None:
        """On an index with text IDs."""
        found = idx.search_ids("item", limit=3)
        self.assertEqual((len(found["ids"]), found["total_hits"]), (3, 5))
        every = idx.search_ids({"kind": "prefix", "prefix": "it"}, exclude_terms=["mug"])
        self.assertEqual(sorted(every["ids"]), [f"p-{i}" for i in range(5)])
        view = MappingProxyType({"kind": "prefix", "prefix": "it"})
        self.assertEqual(idx.search_ids(view)["total_hits"], 5)
        typo = idx.search_ids("enamle", allow_typos=True)
        similar = [{"word": "enamle", "similar": ["enamel"]}]
        self.assertEqual(typo, {"ids": [MUG["uuid"]], "total_hits": 1, "similar_words": similar})
        with self.assertRaisesRegex(RuntimeError, "account_id"):
            idx.search_ids("mug", filter={"account_id": None})
        with self.assertRaisesRegex(RuntimeError, "did you mean `@name`"):
            idx.search_ids("@nme mug", strict_syntax=True)
        self.assertEqual(idx.search_ids("mug missingword", default_operator="and")["total_hits"], 0)
        self.assertEqual(idx.search_ids("enamel-mug", default_operator="and")["total_hits"], 1)
        self.assertEqual(
            idx.search_ids("enamel mu", default_operator="and", prefix_last_term=True)[
                "total_hits"
            ],
            1,
        )
        self.assertEqual(
            idx.search_ids("enamel mu ", default_operator="and", prefix_last_term=True)[
                "total_hits"
            ],
            0,
        )
        self.assertEqual(idx.search_ids("mug", search_timeout_ms=0)["total_hits"], 1)

    def exercise_mapped(self, idx) -> None:
        self.assertEqual(idx.upsert(MUG), 1)
        self.assertEqual(idx.upsert({"uuid": f"p-{i}", "name": f"Item {i}"} for i in range(5)), 5)
        self.assertEqual(idx.get_doc(MUG["uuid"]), MUG)
        hit = idx.search("@name mug", filter={"account_id": 7}, include_docs=True)["hits"][0]
        self.assertEqual((hit["id"], hit["doc"]["price"]), (MUG["uuid"], 12.5))
        self.assertEqual(idx.search("mug")["hits"][0]["id"], MUG["uuid"])
        self.assertEqual(idx.search("mug", filter={"account_id": 8})["hits"], [])
        by_price = {"sort": ["-price", "id"], "limit": 1}
        found = idx.search("mug | item", facets=[{"field": "price", "buckets": [10]}], **by_price)
        self.assertEqual(found["next"], [12.5, MUG["uuid"]])
        counts = found["facets"]["price"]
        self.assertEqual([r["count"] for r in counts["ranges"]], [0, 1])
        self.assertEqual(counts["without_value"], 5)
        after = idx.search("mug | item", after=found["next"], **by_price)
        self.assertIsNone(after["next"][0])
        self.assertEqual(idx.search("mug", filter={"price": {"min": 13}})["hits"], [])
        similar = [{"word": "enamle", "similar": ["enamel"]}]
        typo = idx.search("enamle mug", allow_typos=True)
        self.assertEqual((typo["similar_words"], typo["hits"][0]["id"]), (similar, MUG["uuid"]))
        self.assertNotIn("similar_words", idx.search("enamle mug"))
        self.assertEqual(idx.search("mug", typed_words_first=False), idx.search("mug"))
        with self.assertRaisesRegex(RuntimeError, "make the index again"):
            idx.search("mug", typed_words_first=True)
        meant = idx.search("@name enamle mug", suggest_spelling=True)
        self.assertEqual(meant["did_you_mean"], "@name enamel mug")
        self.assertNotIn("did_you_mean", idx.search("enamle mug"))
        with self.assertRaisesRegex(RuntimeError, "did you mean `@name`"):
            idx.search("@nme mug", strict_syntax=True)
        self.assertEqual(idx.search("mug missingword", default_operator="and")["hits"], [])
        self.assertEqual(
            idx.search("enamel-mug", default_operator="and")["hits"][0]["id"], MUG["uuid"]
        )
        self.assertEqual(
            idx.search("enamel mu", default_operator="and", prefix_last_term=True)["hits"][0]["id"],
            MUG["uuid"],
        )
        self.assertEqual(
            idx.search("enamel mu ", default_operator="and", prefix_last_term=True)["hits"], []
        )
        self.assertEqual(idx.search("mug", search_timeout_ms=500), idx.search("mug"))
        self.assertEqual(idx.complete("mu", search_timeout_ms=0), ["mug"])
        with self.assertRaisesRegex(RuntimeError, "search_timeout_ms|invalid type"):
            idx.search("mug", search_timeout_ms="soon")
        with self.assertRaises(RuntimeError):
            idx.search("mug", filter={"account_id": None})
        self.assertEqual(idx.complete("Enamel mu", limit=3, filter={"account_id": 7}), ["Enamel mug"])
        self.assertEqual(idx.complete("Enamel mu", filter={"account_id": 8}), [])
        self.assertEqual(idx.complete("mu"), ["mug"])
        with self.assertRaises(RuntimeError):
            idx.complete("mu", filter={"account_id": None})
        self.exercise_ids(idx)

        self.assertEqual(idx.update(MUG["uuid"], {"state": "sold"}), {"count": 1, "missing": []})
        self.assertEqual(idx.get_doc(MUG["uuid"]), {**MUG, "state": "sold"})
        self.assertEqual(idx.update("none", {"price": 1}), {"count": 0, "missing": ["none"]})
        self.assertEqual(
            idx.update([{"uuid": "p-1", "price": 2}, {"uuid": "none", "price": 1}]),
            {"count": 1, "missing": ["none"]},
        )
        report = idx.sync([MUG, {"uuid": "p-2", "name": "Item 2"}])
        self.assertEqual(report, {"written": 1, "unchanged": 1, "deleted": 4})

        def broken():
            yield MUG
            raise OSError("source failed")

        with self.assertRaisesRegex(OSError, "source failed"):
            idx.sync(broken())
        with self.assertRaisesRegex(RuntimeError, "allow_empty"):
            idx.sync([])
        with self.assertRaisesRegex(RuntimeError, "did you mean `name`"):
            idx.upsert({"uuid": "x", "nmae": "typo"})
        self.assertEqual(idx.delete("p-2"), 1)
        idx.persist()
        self.assertEqual(idx.get_docs(["p-2", MUG["uuid"]]), [None, MUG])

    def test_from_config(self) -> None:
        with tempfile.TemporaryDirectory(prefix="talon_py_cfg_") as tmp:
            config = Path(tmp) / "talonsearch.json"
            config.write_text(
                '{"data_dir": "data", "indexes": {"products": {"fields": {"name": "title", "price": "keep"}, "source": {"url": "$X", "table": "t"}}}}'
            )
            with TalonNativeIndex.from_config("products", config=config) as idx:
                idx.upsert({"id": 1, "name": "Mug", "price": 3})
                with TalonNativeIndex.from_config(
                    "products", config=config, read_only=True
                ) as reader:
                    self.assertEqual(reader.get_doc(1)["price"], 3)
            with self.assertRaisesRegex(KeyError, "it has products"):
                TalonNativeIndex.from_config("nope", config=config)

            # So it does when a field became private after the index was built.
            notes = '{"data_dir": "notes", "indexes": {"shops": {"fields": {"name": "title", "notes": "ROLE"}}}}'
            config.write_text(notes.replace("ROLE", "text"))
            TalonNativeIndex.from_config("shops", config=config).close()
            config.write_text(notes.replace("ROLE", "private"))
            with self.assertRaisesRegex(RuntimeError, "before `notes` was `private`"):
                TalonNativeIndex.from_config("shops", config=config, read_only=True)
            shutil.rmtree(Path(tmp) / "notes")
            TalonNativeIndex.from_config("shops", config=config).close()
            TalonNativeIndex.from_config("shops", config=config, read_only=True).close()

            # Read-only config open refuses mismatch when require_customer_filter is enabled, and recovers after rebuild.
            config.write_text(
                '{"data_dir": "strict_data", "indexes": {"shops": {"fields": {"name": "title", "shop": "customer"}}}}'
            )
            with TalonNativeIndex.from_config("shops", config=config) as idx:
                idx.upsert({"id": 1, "name": "Mug", "shop": 7})
            config.write_text(
                '{"data_dir": "strict_data", "indexes": {"shops": {"fields": {"name": "title", "shop": "customer"}, "require_customer_filter": true}}}'
            )
            with self.assertRaisesRegex(RuntimeError, "without `require_customer_filter`"):
                TalonNativeIndex.from_config("shops", config=config, read_only=True)
            shutil.rmtree(Path(tmp) / "strict_data" / "shops")
            with TalonNativeIndex.from_config("shops", config=config) as idx:
                idx.upsert([{"id": 1, "name": "Mug", "shop": 7}, {"id": 2, "name": "Mug", "shop": 8}])
                with TalonNativeIndex.from_config(
                    "shops", config=config, read_only=True
                ) as reader:
                    with self.assertRaisesRegex(RuntimeError, "require_customer_filter"):
                        reader.search("mug")
                    self.assertEqual(
                        [h["id"] for h in reader.search("mug", filter={"shop": 7})["hits"]],
                        [1],
                    )

            # Swapped customer/filter field roles must be rejected until rebuilt.
            config.write_text(
                json.dumps(
                    {
                        "data_dir": "swap_data",
                        "indexes": {
                            "items": {
                                "fields": {
                                    "name": "title",
                                    "region": "customer",
                                    "shop": "filter",
                                },
                                "require_customer_filter": True,
                            }
                        },
                    }
                )
            )
            with TalonNativeIndex.from_config("items", config=config) as idx:
                idx.upsert({"id": 1, "name": "Mug", "region": 1, "shop": "7"})
            config.write_text(
                json.dumps(
                    {
                        "data_dir": "swap_data",
                        "indexes": {
                            "items": {
                                "fields": {
                                    "name": "title",
                                    "shop": "customer",
                                    "region": "filter",
                                },
                                "require_customer_filter": True,
                            }
                        },
                    }
                )
            )
            with self.assertRaisesRegex(RuntimeError, "customer field `region`, not `shop`"):
                TalonNativeIndex.from_config("items", config=config, read_only=True)
            shutil.rmtree(Path(tmp) / "swap_data" / "items")
            with TalonNativeIndex.from_config("items", config=config) as idx:
                idx.upsert(
                    [
                        {"id": 1, "name": "Mug", "shop": 7, "region": "west"},
                        {"id": 2, "name": "Mug", "shop": 8, "region": "west"},
                    ]
                )
                with TalonNativeIndex.from_config(
                    "items", config=config, read_only=True
                ) as reader:
                    self.assertEqual(
                        [h["id"] for h in reader.search("mug", filter={"shop": 7})["hits"]],
                        [1],
                    )

            # Malformed require_customer_filter values must fail strictly; bool and omitted succeed.
            for bad in ("true", "false", 1, None):
                config.write_text(
                    json.dumps(
                        {
                            "data_dir": "swap_data",
                            "indexes": {
                                "items": {
                                    "fields": {
                                        "name": "title",
                                        "shop": "customer",
                                        "region": "filter",
                                    },
                                    "require_customer_filter": bad,
                                }
                            },
                        }
                    )
                )
                with self.assertRaisesRegex(ValueError, "must be a boolean"):
                    TalonNativeIndex.from_config("items", config=config, read_only=True)
            for extra in ({"require_customer_filter": False}, {}):
                config.write_text(
                    json.dumps(
                        {
                            "data_dir": "swap_data",
                            "indexes": {
                                "items": {
                                    "fields": {
                                        "name": "title",
                                        "shop": "customer",
                                        "region": "filter",
                                    },
                                    **extra,
                                }
                            },
                        }
                    )
                )
                with TalonNativeIndex.from_config(
                    "items", config=config, read_only=True
                ) as reader:
                    self.assertEqual(
                        [h["id"] for h in reader.search("mug", filter={"shop": 7})["hits"]],
                        [1],
                    )

            config.write_text('{"data_dir": "${TALON_TEST_DIR}", "indexes": {"products": {}}}')
            for env in ({}, {"TALON_TEST_DIR": ""}):
                with (
                    mock.patch.dict(os.environ, env),
                    self.assertRaisesRegex(RuntimeError, "TALON_TEST_DIR is not set"),
                ):
                    TalonNativeIndex.from_config("products", config=config)

    def test_library_path_from_the_environment(self) -> None:
        with tempfile.TemporaryDirectory(prefix="talon_py_lib_") as tmp:
            missing = str(Path(tmp) / "missing.so")
            with (
                mock.patch.dict(os.environ, {"TALONSEARCH_LIB_PATH": missing}),
                self.assertRaisesRegex(FileNotFoundError, f"TALONSEARCH_LIB_PATH .*{re.escape(missing)}"),
            ):
                TalonNativeIndex.version()
        with mock.patch.dict(os.environ, {"TALONSEARCH_LIB_PATH": ""}):
            self.assertIn("+", TalonNativeIndex.version())

    def test_library_of_an_installed_release(self) -> None:
        with tempfile.TemporaryDirectory(prefix="talon_py_home_") as tmp:
            home = Path(tmp)
            lib = home / ".local/share/talonsearch/current/lib"
            lib.mkdir(parents=True)
            for name in ("libtalonsearch_ffi.so", "libtalonsearch_ffi.dylib", "talonsearch_ffi.dll"):
                (lib / name).touch()
            installed_copy = home / "a/b/c/d/native.py"  # Outside of a checkout.
            with (
                mock.patch.dict(os.environ, {"TALONSEARCH_LIB_PATH": ""}),
                mock.patch.object(native, "__file__", str(installed_copy)),
                mock.patch.object(Path, "home", return_value=home),
            ):
                self.assertEqual(Path(native._resolve_library_path(None)).parent, lib)

    def test_library_is_not_taken_from_the_current_folder(self) -> None:
        with tempfile.TemporaryDirectory(prefix="talon_py_none_") as tmp:
            for system in ("darwin", "win32", "linux"):
                with (
                    self.subTest(system),
                    mock.patch.dict(os.environ, {"TALONSEARCH_LIB_PATH": ""}),
                    mock.patch.object(sys, "platform", system),
                    mock.patch.object(Path, "is_file", return_value=False),
                    mock.patch.object(Path, "home", return_value=Path(tmp)),
                ):
                    if system == "linux":
                        self.assertEqual(native._resolve_library_path(None), "libtalonsearch_ffi.so")
                    else:
                        with self.assertRaisesRegex(FileNotFoundError, "TALONSEARCH_LIB_PATH"):
                            native._resolve_library_path(None)

    def test_an_installed_package_takes_no_library_from_the_folders_above(self) -> None:
        with tempfile.TemporaryDirectory(prefix="talon_py_above_") as tmp:
            root = Path(tmp).resolve()
            build = root / "target/release/libtalonsearch_ffi.so"
            build.parent.mkdir(parents=True)
            build.touch()
            for place, found in (
                ("venv/Lib/site-packages/talonsearch", "libtalonsearch_ffi.so"),
                ("packages/python/src/talonsearch", str(build)),
            ):
                with (
                    self.subTest(place),
                    mock.patch.dict(os.environ, {"TALONSEARCH_LIB_PATH": ""}),
                    mock.patch.object(sys, "platform", "linux"),
                    mock.patch.object(native, "__file__", str(root / place / "native.py")),
                    mock.patch.object(Path, "home", return_value=root),
                ):
                    self.assertEqual(native._resolve_library_path(None), found)

    def test_a_filter_means_the_same_without_json(self) -> None:
        values = [None, "", " ", "active", "acme", "7", "2024", "a\x00b", 0, 7, 2024, -1, 2**32, 1.5]
        values += [7.0, float("nan"), True, False, [], [7], ["active"], [None]]
        values += [{}, {"not": "active"}, {"min": 2024}, {"min": None}]
        names = ["shop", "status", "year", "title", "nothing", "", None]
        listed = {"status": "filter", "title": "title", "year": "number"}
        for fields in (listed, {**listed, "shop": "customer"}):
            with (
                tempfile.TemporaryDirectory(prefix="talon_py_filter_") as tmp,
                TalonNativeIndex.open_or_create(Path(tmp) / "idx", schema={"fields": fields}) as idx,
            ):
                rows = [("active", 7), ("acme", 8), ("", 0), ("true", 1)]
                idx.upsert(
                    {
                        "id": i,
                        "title": "alpha",
                        "status": status,
                        "year": 2023 + i % 2,
                        **({"shop": shop} if "shop" in fields else {}),
                    }
                    for i, (status, shop) in enumerate(rows)
                )

                def outcome(flt: object, limit: int) -> object:
                    try:
                        found = idx.search("alpha", filter=flt, limit=limit)
                        # JSON has fewer digits.
                        hits = [(h["id"], round(h["score"], 5)) for h in found["hits"]]
                        return hits, found["total_hits"]
                    except Exception as e:
                        # The command around the filter moves the place.
                        return re.sub(r" at line 1 column \d+", "", repr(e))

                class Status:
                    def __str__(self) -> str:
                        return "active"

                filters: list[object] = [{k: v} for k in names for v in values]
                filters += [{"shop": 7, "status": None}, {"status": "acme", "year": {"min": None}}]
                filters += [None, {}, {"status": Status()}, {"status": float("nan")}]
                for flt in ("", "status", 0, 7, False, True, 0.0, [], ["status"], [7], (), [{}]):
                    filters.append(flt)
                    for limit in (256, 257):
                        with self.assertRaisesRegex(RuntimeError, "`filter` must be an object"):
                            idx.search("alpha", filter=flt, limit=limit)
                    with self.assertRaisesRegex(RuntimeError, "`filter` must be an object"):
                        idx.sync([{"id": 1, "title": "alpha"}], filter=flt)
                self.assertEqual(idx.stats()["documents"], len(rows))
                for flt in filters:
                    with self.subTest(fields=fields, filter=flt):
                        self.assertEqual(outcome(flt, 256), outcome(flt, 257))
                if "shop" in fields:
                    # One customer still goes without JSON.
                    with mock.patch.object(idx, "_exec_json", side_effect=AssertionError("used JSON")):
                        self.assertEqual(idx.search("alpha", filter={"shop": 8})["hits"][0]["id"], 1)
                        self.assertEqual(idx.search("alpha", filter={})["total_hits"], len(rows))
                else:
                    with self.assertRaisesRegex(RuntimeError, "unknown filter field `shop`"):
                        idx.search("alpha", filter={"shop": 7})

    def test_a_value_can_close_the_index_while_it_becomes_json(self) -> None:
        class Closing:
            def __init__(self, index: TalonNativeIndex) -> None:
                self.index = index

            def __str__(self) -> str:
                # From another thread, which would wait for a lock that the search held.
                other = threading.Thread(target=self.index.close, daemon=True)
                other.start()
                other.join(10)
                assert not other.is_alive()
                return "active"

        for limit in (256, 257):
            with tempfile.TemporaryDirectory() as tmp:
                idx = TalonNativeIndex.open_or_create(tmp, schema={"fields": {"status": "filter"}})
                idx.upsert({"id": 1, "status": "active"})
                with self.assertRaisesRegex(RuntimeError, "^TalonNativeIndex has been closed$"):
                    idx.search("*", filter={"status": Closing(idx)}, limit=limit)

    def test_a_switch_is_true_or_false(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, TalonNativeIndex.open_or_create(tmp) as idx:
            idx.upsert({"id": 1, "title": "alpha"})
            for limit in (256, 257):
                for name in ("need_exact_total", "enable_proximity_boost"):
                    for value in (True, False):
                        self.assertEqual(idx.search("alpha", limit=limit, **{name: value})["total_hits"], 1)
                    for value in ("false", "true", "", 0, 1, []):
                        with self.subTest(limit=limit, name=name, value=value), self.assertRaises(RuntimeError):
                            idx.search("alpha", limit=limit, **{name: value})

    def test_text_is_escaped_unless_told_not_to(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, TalonNativeIndex.open_or_create(tmp) as idx:
            idx.upsert({"id": 1, "title": "salt & <b>"})
            for value, text in ((None, "&amp; &lt;b&gt;"), (True, "&amp; &lt;b&gt;"), (False, "& <b>")):
                with self.subTest(value=value):
                    found = idx.search("salt", highlight=True, highlight_escape_html=value)
                    self.assertEqual(found["hits"][0]["highlighted_title"], f"<mark>salt</mark> {text}")
            for value in ("false", "", 0, 1, []):
                with self.subTest(value=value), self.assertRaises(RuntimeError):
                    idx.search("salt", highlight=True, highlight_escape_html=value)

    def test_a_search_that_failed_is_not_run_again(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, TalonNativeIndex.open_or_create(tmp) as idx:
            body = "tea " + "mug " * 500
            idx.upsert({"id": i, "body": body} for i in range(6000))
            with mock.patch.object(idx, "_exec_json", side_effect=AssertionError("searched again")):
                with self.assertRaisesRegex(RuntimeError, "`search_timeout_ms`"):
                    idx.search('"' + "mug " * 200 + 'tea"~32')
                with self.assertRaisesRegex(RuntimeError, "the most is 256"):
                    idx.search('"' + "mug " * 257 + '"')

    def test_requests_go_on_after_a_refused_and_a_late_answer(self) -> None:
        with socket.socket() as server:
            server.bind(("127.0.0.1", 0))
            client = TalonHttpClient(f"http://127.0.0.1:{server.getsockname()[1]}", timeout=0.3)
            with self.assertRaises(ConnectionRefusedError):
                client.list_indexes()

            server.listen()
            silent = threading.Event()

            def serve() -> None:
                late, _ = server.accept()
                silent.wait(10)
                ready, _ = server.accept()
                with late, ready:
                    ready.recv(65536)
                    ready.sendall(b'HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]')

            thread = threading.Thread(target=serve, daemon=True)
            thread.start()
            with self.assertRaises(TimeoutError):
                client.list_indexes()
            silent.set()
            self.assertEqual(client.list_indexes(), [])
            thread.join(10)
            client.close()

    def test_only_reads_are_sent_again(self) -> None:
        """Also for an index or a document that is called like a route."""
        with socket.socket() as server:
            server.bind(("127.0.0.1", 0))
            server.listen()
            got: list[str] = []

            def serve() -> None:
                while True:
                    connection, _ = server.accept()
                    with connection:
                        request = connection.recv(65536).split(b" HTTP")[0].decode()
                        got.append(request)
                    # Its second attempt, too.
                    if got[-2:] == ["GET /health"] * 2:
                        return

            thread = threading.Thread(target=serve, daemon=True)
            thread.start()
            client = TalonHttpClient(f"http://127.0.0.1:{server.getsockname()[1]}", timeout=5)
            for call, sent in [
                (lambda: client.search_ids("a", "mug"), ["POST /indexes/a/ids"] * 2),
                (lambda: client.search("ids", "mug"), ["POST /indexes/ids/search"] * 2),
                (lambda: client.create_index("ids"), ["POST /indexes/ids"]),
                (lambda: client.create_index("search"), ["POST /indexes/search"]),
                (lambda: client.delete_index("ids"), ["DELETE /indexes/ids"]),
                (lambda: client.update("a", "ids", {"x": 1}), ["PATCH /indexes/a/documents/ids"]),
            ]:
                got.clear()
                with self.assertRaises(ConnectionError):
                    call()
                self.assertEqual(got, sent)
            with self.assertRaises(ConnectionError):
                client.health()
            thread.join(5)

    def exercise_several(self, search: Any, complete: Any, is_http: bool) -> None:
        """Runs the table of tests that all clients share."""

        def error_of(call: Any, *args: Any, **kwargs: Any) -> str:
            with self.assertRaises((RuntimeError, ValueError)) as caught:
                call(*args, **kwargs)
            return str(caught.exception)

        for case in SEVERAL["searches"] + SEVERAL["completions"]:
            names, options = case["indexes"], case.get("options", {})
            if not is_http and "gone" in names:
                continue
            with self.subTest(case=case, is_http=is_http):
                is_search = case in SEVERAL["searches"]
                query = case.get("query") or case["q"]
                call = search if is_search else complete
                if "error" in case:
                    self.assertIn(case["error"], error_of(call, names, query, **options))
                    continue
                found = call(names, query, **options)
                if not is_search:
                    self.assertEqual(found, case["completions"])
                    continue
                hits = found["hits"]
                self.assertEqual([[h["index"], h["id"]] for h in hits], case["hits"])
                self.assertEqual(found["total_hits"], case.get("total", len(hits)))
                self.assertEqual(found.get("similar_words"), case.get("similar_words"))
                self.assertEqual(hits[0].get("highlighted_title"), case.get("title"))
        self.assertIn("limt", error_of(search, ["y2025"], "overtime", limt=3))

    def test_several_native(self) -> None:
        with tempfile.TemporaryDirectory(prefix="talon_py_several_") as tmp:
            opened = {}
            for name, index in SEVERAL["indexes"].items():
                opened[name] = TalonNativeIndex.create_empty(Path(tmp) / name, schema=index["schema"])
                opened[name].upsert(index["docs"])

            def named(names: list[str]) -> dict[str, TalonNativeIndex]:
                return {name: opened[name] for name in names}

            self.exercise_several(
                lambda names, q, **o: TalonNativeIndex.search_indexes(named(names), q, **o),
                lambda names, q, **o: TalonNativeIndex.complete_indexes(named(names), q, **o),
                is_http=False,
            )
            for index in opened.values():
                index.close()
            with self.assertRaisesRegex(RuntimeError, "index 'y2025' has been closed"):
                TalonNativeIndex.search_indexes(named(["y2025"]), "overtime")

    def test_a_search_can_turn_typed_words_first_off(self) -> None:
        with (
            tempfile.TemporaryDirectory() as tmp,
            TalonNativeIndex.create_empty(Path(tmp) / "idx", schema={"typed_words_first": True}) as idx,
        ):
            idx.upsert([{"id": 1, "title": "jumps"}, {"id": 2, "title": "jumping"}])
            for asked, wanted in ((None, [2, 1]), (True, [2, 1]), (False, [1, 2])):
                for timeout in (None, 500):
                    found = idx.search("jumping", typed_words_first=asked, search_timeout_ms=timeout)
                    self.assertEqual([hit["id"] for hit in found["hits"]], wanted, (asked, timeout))

    def test_mapped_native(self) -> None:
        with (
            tempfile.TemporaryDirectory(prefix="talon_py_map_") as tmp,
            TalonNativeIndex.open_or_create(Path(tmp) / "idx", schema=PRODUCTS) as idx,
        ):
            self.exercise_mapped(idx)

    def test_http_uds_and_ctypes_live_sync(self) -> None:
        daemon_bin = REPO_ROOT / "target" / "release" / (
            "talonsearchd.exe" if sys.platform == "win32" else "talonsearchd"
        )
        with tempfile.TemporaryDirectory(prefix="talon_py_test_") as tmp:
            data_dir = Path(tmp) / "data"
            unix_sock = None if sys.platform == "win32" else str(Path(tmp) / "http.sock")
            cmd = [str(daemon_bin), "--data-dir", str(data_dir), "--http", "127.0.0.1:0"]
            if unix_sock:
                cmd += ["--http-unix", unix_sock]

            proc = subprocess.Popen(
                cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
            )
            try:
                assert proc.stdout is not None
                deadline = time.monotonic() + 5.0
                ready = False
                while time.monotonic() < deadline:
                    line = proc.stdout.readline()
                    if "READY" in line:
                        ready = True
                        break
                    if proc.poll() is not None:
                        break
                self.assertTrue(ready, "talonsearchd printed READY")
                # Before that, it said which port it got.
                assert proc.stderr is not None
                said = (re.search(r"listening on (http://127\.0\.0\.1:\d+)", s) for s in proc.stderr)
                url = next(found[1] for found in said if found)

                with (
                    TalonHttpClient(url) as http,
                    (
                        TalonHttpClient("http://localhost", unix_socket=unix_sock)
                        if unix_sock
                        else TalonHttpClient(url)
                    ) as uds,
                ):
                    health = http.health()
                    self.assertTrue(health["ok"])
                    self.assertEqual(
                        TalonNativeIndex.version(),
                        f"{health['version']}+{health['git_sha']}",
                    )
                    http.create_index(
                        "articles",
                        schema={
                            "language": "english",
                            "fields": {
                                "tenant_id": "customer",
                                "category": "filter",
                                "status": "filter",
                                "year": "number",
                                "code": "code",
                                "title": "title",
                                "body": "text",
                            },
                            "synonyms": [["writeup", "disciplinary"]],
                        },
                    )
                    self.assertEqual(http.list_indexes(), ["articles"])
                    http.create_index("products", schema=PRODUCTS)
                    self.exercise_mapped(_HttpIndex(http, "products"))
                    http.delete_index("products")
                    for name, index in SEVERAL["indexes"].items():
                        http.create_index(name, schema=index["schema"])
                        http.upsert(name, index["docs"])
                    for client in (http, uds):
                        self.exercise_several(
                            client.search_indexes, client.complete_indexes, is_http=True
                        )
                    with self.assertRaises(TypeError):
                        http.search_indexes("y2025", "overtime")
                    for name in SEVERAL["indexes"]:
                        http.delete_index(name)

                    up = http.upsert(
                        "articles",
                        [
                            {
                                "id": 1,
                                "tenant_id": 7,
                                "category": "law",
                                "status": "active",
                                "year": 2026,
                                "code": "LAW-001",
                                "title": "Paid Family Leave",
                                "body": "Registered nurses qualify for paid family leave.",
                            },
                            {
                                "id": 2,
                                "tenant_id": 7,
                                "category": "form",
                                "status": "active",
                                "year": 2025,
                                "code": "MCQUEEN-02",
                                "title": "Disciplinary Warning Form",
                                "body": "Formal coaching and disciplinary documentation.",
                            },
                        ],
                    )
                    self.assertEqual(up, 2)

                    syn = uds.search("articles", "writeup", highlight=True)
                    self.assertEqual(syn["hits"][0]["id"], 2)

                    ms = uds.msearch(
                        "articles",
                        [{"q": "family", "include_docs": True}, {"q": "overtime", "limit": 5}],
                    )
                    self.assertEqual(len(ms["results"]), 2)
                    self.assertEqual(ms["results"][0]["hits"][0]["doc"]["code"], "LAW-001")

                    # Heterogeneous POST /msearch across numeric-ID and text-ID indexes
                    http.create_index("catalog", schema=PRODUCTS)
                    http.upsert("catalog", [MUG])
                    for client in (http, uds):
                        het = client.msearch_indexes(
                            [
                                {"index": "articles", "q": "family", "include_docs": True},
                                {
                                    "index": "catalog",
                                    "q": "mug",
                                    "filter": {"account_id": 7},
                                    "include_docs": True,
                                },
                            ]
                        )
                        self.assertEqual(len(het["results"]), 2)
                        self.assertEqual(het["results"][0]["hits"][0]["id"], 1)
                        self.assertEqual(het["results"][1]["hits"][0]["id"], MUG["uuid"])
                    with self.assertRaises(TalonHttpError) as missing:
                        http.msearch_indexes([{"index": "missing_idx", "q": "family"}])
                    self.assertEqual((missing.exception.status, missing.exception.code), (404, "index_not_found"))
                    with self.assertRaises(TalonHttpError) as too_many:
                        http.msearch_indexes(itertools.repeat({"index": "articles", "q": "family"}))
                    self.assertEqual(
                        (too_many.exception.status, too_many.exception.code),
                        (400, "batch_too_large"),
                    )
                    http.delete_index("catalog")

                    self.assertEqual(http.get_doc("articles", 1)["code"], "LAW-001")
                    self.assertIsNone(http.get_doc("articles", 999999))
                    docs = http.get_docs("articles", [1, 2, 999999])
                    self.assertEqual([d["id"] if d else None for d in docs], [1, 2, None])

                    # More IDs than one call takes, and two documents too large for one answer.
                    http.create_index("large")
                    http.upsert("large", [{"id": i, "body": "large " * 1_500_000} for i in (1, 2)])
                    many = [1, *[7] * 1500, 2, 1]
                    docs = http.get_docs("large", many)
                    self.assertEqual([d["id"] if d else 7 for d in docs], many)
                    self.assertEqual(http.get_docs("large", []), [])
                    for client in (http, uds):
                        with self.assertRaises(TalonHttpError) as refused:
                            client.search("large", "a" * (5 << 20))
                        self.assertEqual(refused.exception.status, 413)
                        self.assertIn("4 MiB at most", str(refused.exception))
                    http.delete_index("large")

                    http.upsert(
                        "articles",
                        [
                            {
                                "id": 3,
                                "tenant_id": 7,
                                "category": "policy",
                                "status": "active",
                                "year": 2026,
                                "code": "POL-03",
                                "title": "Travel Policy",
                                "body": "Book early.",
                            }
                        ],
                    )
                    self.assertEqual(http.get_doc("articles", 3)["code"], "POL-03")

                    with self.assertRaises(TalonHttpError) as ctx:
                        http.search("articles", "family", filter={"tenant": 7})
                    self.assertEqual(ctx.exception.status, 400)

                    # ctypes native live reader synced via state.shm
                    with TalonNativeIndex.open_read_only_live(data_dir / "articles") as live:
                        fast = live.search(
                            "family | leave",
                            limit=10,
                            filter={"tenant_id": 7, "status": "active"},
                            need_exact_total=True,
                        )
                        self.assertEqual(fast["hits"][0]["id"], 1)
                        self.assertEqual(fast["total_hits"], 1)

                        other_tenant = live.search(
                            "family | leave",
                            limit=10,
                            filter={"tenant_id": 99, "status": "active"},
                            need_exact_total=True,
                        )
                        self.assertEqual(other_tenant["total_hits"], 0)
                        self.assertEqual(other_tenant["hits"], [])
                        with self.assertRaises(RuntimeError):
                            live.search("family", filter={"tenant": 7})
                        with self.assertRaisesRegex(RuntimeError, "the most is 256"):
                            live.search('"' + "family " * 257 + '"')

                        typo = live.search("famliy", allow_typos=True)
                        self.assertEqual(typo["similar_words"][0]["similar"][0], "family")
                        self.assertEqual(live.search("famliy")["hits"], [])
                        meant = live.search("famliy", suggest_spelling=True)
                        self.assertEqual((meant["hits"], meant["did_you_mean"]), ([], "family"))

                        infix = live.search("@(title,code) *ueen*")
                        self.assertEqual(infix["hits"][0]["id"], 2)

                        http.delete("articles", [2, 3])
                        self.assertIsNone(live.get_doc(2))
                        self.assertIsNone(live.get_doc(3))

                        http.persist("articles")
                        http.compact("articles")
                        after = live.search(
                            '"paid family leave"', highlight=True, include_docs=True
                        )
                        self.assertEqual(after["hits"][0]["id"], 1)
                        self.assertIn("<mark>", after["hits"][0]["snippet"])
                        self.assertIn("<mark>", after["hits"][0]["highlighted_title"])
                        self.assertEqual(after["hits"][0]["doc"]["code"], "LAW-001")

                    # Embedded standalone + writer.lock
                    emb_dir = Path(tmp) / "embedded"
                    customers = {"fields": {"tenant_id": "customer", "title": "title", "body": "text"}}
                    with TalonNativeIndex.open_or_create(emb_dir, schema=customers) as emb:
                        with self.assertRaises(RuntimeError):
                            TalonNativeIndex.open(emb_dir)
                        emb.upsert(
                            {"id": 10, "title": "Embedded Python", "body": "Zero IPC native search"}
                        )
                        self.assertEqual(emb.search("embedded")["hits"][0]["id"], 10)
                        emb.upsert({"id": 2**64 - 1, "title": "Embedded too"})
                        want = {"ids": array("Q", [10, 2**64 - 1]), "total_hits": 2}
                        self.assertEqual(emb.search_ids("embedded"), want)
                        self.assertEqual(len(emb.search_ids("nothing")["ids"]), 0)
                        emb.delete(2**64 - 1)
                        # Copy prohibition + NUL rejection + concurrent thread-safety
                        import concurrent.futures
                        import copy as _copy

                        with self.assertRaises(TypeError):
                            _copy.copy(emb)
                        with self.assertRaises(ValueError):
                            emb.search("emb\x00edded")
                        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
                            futs = [
                                ex.submit(emb.search, "embedded", limit=5) for _ in range(32)
                            ]
                            for f in futs:
                                self.assertEqual(f.result()["hits"][0]["id"], 10)

                        # Nor does a filter that is none.
                        for flt in ("", 0, False, [], [7]):
                            with self.assertRaisesRegex(TalonHttpError, "`filter` must be an object"):
                                http.search("articles", "family", filter=flt)
                            with self.assertRaisesRegex(TalonHttpError, "`filter` must be an object"):
                                http.sync("articles", [], filter=flt, allow_empty=True)

                        # A phrase, a prefix and an excluded word in one search.
                        def part(kind: str, **rest: Any) -> dict[str, Any]:
                            return {"kind": kind, **rest}

                        combined = part(
                            "combined",
                            all=[part("prefix", prefix="emb")],
                            none=[part("phrase", terms=["no", "such", "phrase"])],
                            prefer=[part("terms", terms=["embedded"])],
                        )
                        req = {"query": combined, "explain": True}
                        hit = emb.search_structured(req)["hits"][0]
                        parts = [p["part"] for p in hit["explanation"]["parts"]]
                        self.assertEqual((hit["id"], parts), (10, ["emb*", "embedded"]))
                        cut = part("phrase", terms=["mbedd"], open_start=True, open_end=True)
                        self.assertEqual(emb.search_structured({"query": cut})["hits"][0]["id"], 10)
                        combined["none"] = combined["all"]
                        self.assertEqual(emb.search_structured(req)["hits"], [])
                        self.assertEqual(http.search_structured("articles", req)["hits"], [])
                        with self.assertRaisesRegex(TalonHttpError, "needs something in"):
                            http.search_structured("articles", {"query": {"kind": "combined"}})

                        # A tenant without a value never means every tenant.
                        http.create_index("tenants", schema=customers)
                        http.upsert("tenants", {"id": 1, "title": "embedded"})
                        json_only = "application/json, application/octet-stream;q=0"
                        for headers in [{}, {"Accept": json_only}, {"accept": json_only}]:
                            with TalonHttpClient("http://localhost", unix_socket=unix_sock, headers=headers) as own:
                                found = own.search_ids("tenants", "embedded")
                            self.assertEqual(found, {"ids": array("Q", [1]), "total_hits": 1})
                        for flt in ({"tenant_id": None}, {"tenant_id": [None]}, {"tenant_id": ""}):
                            key = next(iter(flt))
                            for call in (
                                lambda: emb.search("embedded", filter=flt),
                                lambda: emb.search("embedded", filter=flt, highlight=True),
                                lambda: emb.msearch([{"q": "embedded", "filter": flt}]),
                                lambda: emb.search_structured(
                                    {"query": {"kind": "match_all"}, "filter": flt}
                                ),
                                lambda: emb.sync([], filter=flt, allow_empty=True),
                                lambda: http.search("tenants", "embedded", filter=flt),
                                lambda: http.sync("tenants", [], filter=flt, allow_empty=True),
                            ):
                                with self.assertRaisesRegex(Exception, key):
                                    call()
                        http.delete_index("tenants")

                        # state.shm writer_health: omitted when unset, lossless >2^53 source_lsn when set
                        with TalonNativeIndex.open_read_only_live(
                            os.path.join(data_dir, "articles")
                        ) as live_health:
                            self.assertNotIn("writer_health", live_health.stats())
                            self.assertNotIn("writer_health", http.stats("articles"))
                            import struct

                            shm_path = os.path.join(data_dir, "articles", "state.shm")
                            with open(shm_path, "r+b") as fh:
                                fh.seek(24)
                                fh.write(
                                    struct.pack(
                                        "<QQQQQ",
                                        1,
                                        1_700_000_005_000,
                                        1_700_000_004_000,
                                        9_007_199_254_741_523,
                                        2,
                                    )
                                )
                            expected_health = {
                                "state": "ready",
                                "heartbeat_ms": 1_700_000_005_000,
                                "last_sync_ms": 1_700_000_004_000,
                                "source_lsn": "9007199254741523",
                            }
                            self.assertEqual(live_health.stats().get("writer_health"), expected_health)
                            self.assertEqual(http.stats("articles").get("writer_health"), expected_health)

                    # Atomic index aliases
                    self.assertEqual(http.list_aliases(), {})
                    http.create_index("articles_v2")
                    http.upsert("articles_v2", {"id": 99, "title": "Solar Lantern"})
                    created = http.set_alias("live", "articles")
                    self.assertEqual(
                        created,
                        {"ok": True, "alias": "live", "index": "articles", "previous": None},
                    )
                    self.assertEqual(http.list_aliases(), {"live": "articles"})
                    self.assertEqual(http.search("live", "family")["hits"][0]["id"], 1)
                    with self.assertRaises(TalonHttpError) as ctx:
                        http.delete_index("articles")
                    self.assertEqual((ctx.exception.status, ctx.exception.code), (409, "index_has_aliases"))
                    with self.assertRaises(TalonHttpError) as ctx:
                        http.delete_index("live")
                    self.assertEqual((ctx.exception.status, ctx.exception.code), (409, "is_alias"))
                    swapped = http.set_alias("live", "articles_v2")
                    self.assertEqual(
                        swapped,
                        {
                            "ok": True,
                            "alias": "live",
                            "index": "articles_v2",
                            "previous": "articles",
                        },
                    )
                    self.assertEqual(http.search("live", "lantern")["hits"][0]["id"], 99)

                    proxy_paths: list[str] = []

                    class AliasOnlyProxy(BaseHTTPRequestHandler):
                        def _forward(self) -> None:
                            proxy_paths.append(f"{self.command} {self.path}")
                            if not self.path.startswith("/indexes/live/sync"):
                                payload = b'{"ok":false,"code":"forbidden","error":"alias-only proxy"}'
                                self.send_response(403)
                                self.send_header("Content-Type", "application/json")
                                self.send_header("Content-Length", str(len(payload)))
                                self.end_headers()
                                self.wfile.write(payload)
                                return
                            length = int(self.headers.get("Content-Length", "0"))
                            body = self.rfile.read(length) if length else None
                            req = urllib.request.Request(
                                f"{url}{self.path}",
                                data=body,
                                method=self.command,
                                headers={"Content-Type": self.headers.get("Content-Type", "application/json")},
                            )
                            try:
                                with urllib.request.urlopen(req, timeout=5) as resp:
                                    raw = resp.read()
                                    self.send_response(resp.status)
                                    self.send_header("Content-Type", "application/json")
                                    self.send_header("Content-Length", str(len(raw)))
                                    self.end_headers()
                                    self.wfile.write(raw)
                            except urllib.error.HTTPError as exc:
                                raw = exc.read()
                                self.send_response(exc.code)
                                self.send_header("Content-Type", "application/json")
                                self.send_header("Content-Length", str(len(raw)))
                                self.end_headers()
                                self.wfile.write(raw)

                        do_POST = _forward
                        do_DELETE = _forward

                        def log_message(self, format: str, *args: Any) -> None:
                            return

                    proxy_srv = ThreadingHTTPServer(("127.0.0.1", 0), AliasOnlyProxy)
                    proxy_thread = threading.Thread(target=proxy_srv.serve_forever, daemon=True)
                    proxy_thread.start()
                    try:
                        with TalonHttpClient(f"http://127.0.0.1:{proxy_srv.server_port}") as proxied:

                            def swap_mid_sync():
                                yield {"id": 99, "title": "Solar Lantern"}
                                http.set_alias("live", "articles")
                                yield {"id": 100, "title": "Camp Stove"}

                            self.assertEqual(
                                proxied.sync("live", swap_mid_sync()),
                                {"written": 1, "unchanged": 1, "deleted": 0},
                            )
                            self.assertGreaterEqual(len(proxy_paths), 3)
                            for entry in proxy_paths:
                                self.assertRegex(entry, r"^(POST|DELETE) /indexes/live/sync(/|$)")
                    finally:
                        proxy_srv.shutdown()
                        proxy_srv.server_close()
                        proxy_thread.join(timeout=2)
                    self.assertEqual(http.stats("articles_v2")["documents"], 2)
                    self.assertIsNone(http.get_doc("articles", 100))
                    self.assertEqual(http.delete_alias("live"), {"ok": True})
                    self.assertEqual(http.list_aliases(), {})
                    http.delete_index("articles_v2")

                    http.delete_index("articles")
                    self.assertEqual(http.list_indexes(), [])
            finally:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
                if proc.stdout is not None:
                    proc.stdout.close()
                if proc.stderr is not None:
                    proc.stderr.close()


if __name__ == "__main__":
    unittest.main()

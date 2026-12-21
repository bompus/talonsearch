import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(REPO_ROOT / "packages" / "python" / "src"))

from talonsearch import TalonHttpClient, TalonHttpError, TalonNativeIndex  # noqa: E402


class TalonPythonClientTest(unittest.TestCase):
    def test_http_uds_and_ctypes_live_sync(self) -> None:
        daemon_bin = REPO_ROOT / "target" / "release" / (
            "talonsearchd.exe" if sys.platform == "win32" else "talonsearchd"
        )
        with tempfile.TemporaryDirectory(prefix="talon_py_test_") as tmp:
            data_dir = Path(tmp) / "data"
            port = 19200 + (os.getpid() % 800)
            unix_sock = None if sys.platform == "win32" else str(Path(tmp) / "http.sock")
            cmd = [str(daemon_bin), "--data-dir", str(data_dir), "--http", f"127.0.0.1:{port}"]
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

                with (
                    TalonHttpClient(f"http://127.0.0.1:{port}") as http,
                    (
                        TalonHttpClient("http://localhost", unix_socket=unix_sock)
                        if unix_sock
                        else TalonHttpClient(f"http://127.0.0.1:{port}")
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
                            "stemmer": "english",
                            "min_infix_len": 2,
                            "synonyms": [["writeup", "disciplinary"]],
                        },
                    )
                    self.assertEqual(http.list_indexes(), ["articles"])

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
                    self.assertEqual(up["count"], 2)

                    syn = uds.search("articles", "writeup", highlight_body=True)
                    self.assertEqual(syn["hits"][0]["id"], 2)

                    ms = uds.msearch(
                        "articles",
                        [{"q": "family", "include_docs": True}, {"q": "overtime", "limit": 5}],
                    )
                    self.assertEqual(len(ms["results"]), 2)
                    self.assertEqual(ms["results"][0]["hits"][0]["doc"]["code"], "LAW-001")

                    self.assertEqual(http.get_doc("articles", 1)["code"], "LAW-001")
                    self.assertIsNone(http.get_doc("articles", 999999))
                    docs = http.get_docs("articles", [1, 2, 999999])
                    self.assertEqual([d["id"] if d else None for d in docs], [1, 2, None])

                    http.ingest_segment(
                        "articles",
                        [
                            {
                                "id": 3,
                                "tenant_id": 7,
                                "category": "policy",
                                "status": "active",
                                "year": 2026,
                                "code": "SEG-03",
                                "title": "Segment Ingest Policy",
                                "body": "Direct immutable segment ingest.",
                            }
                        ],
                    )
                    self.assertEqual(http.get_doc("articles", 3)["code"], "SEG-03")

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
                        with self.assertRaises(ValueError):
                            live.search("family", filter={"tenant": 7})

                        infix = live.search("@(title,code) *ueen*")
                        self.assertEqual(infix["hits"][0]["id"], 2)

                        http.delete_batch("articles", [2, 3])
                        self.assertIsNone(live.get_doc(2))
                        self.assertIsNone(live.get_doc(3))

                        http.compact("articles")
                        after = live.search(
                            '"paid family leave"', highlight_body=True, include_docs=True
                        )
                        self.assertEqual(after["hits"][0]["id"], 1)
                        self.assertIn("<mark>", after["hits"][0]["snippet"])
                        self.assertEqual(after["hits"][0]["doc"]["code"], "LAW-001")

                    # Embedded standalone + writer.lock
                    emb_dir = Path(tmp) / "embedded"
                    with TalonNativeIndex.open_or_create(emb_dir) as emb:
                        with self.assertRaises(RuntimeError):
                            TalonNativeIndex.open(emb_dir)
                        emb.upsert(
                            {"id": 10, "title": "Embedded Python", "body": "Zero IPC native search"}
                        )
                        self.assertEqual(emb.search("embedded")["hits"][0]["id"], 10)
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

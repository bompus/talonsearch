import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { registerTalonRoutes } from "../src/elysia.ts";
import { TalonHttpClient } from "../src/http.ts";
import { TalonIpcClient } from "../src/ipc.ts";
import { TalonNativeIndex } from "../src/native.ts";

const REPO_ROOT = path.resolve(import.meta.dir, "../../..");
const DAEMON_BIN = path.join(REPO_ROOT, "target/release/talonsearchd");
const LIB_PATH = path.join(
  REPO_ROOT,
  process.platform === "darwin"
    ? "target/release/libtalonsearch_ffi.dylib"
    : "target/release/libtalonsearch_ffi.so",
);

let tmpDir = "";
let daemon: ChildProcess | null = null;
let httpPort = 0;
let httpUnix = "";
let ipcUnix = "";

async function startDaemon(): Promise<void> {
  tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_ts_test_"));
  httpPort = 18700 + (process.pid % 1000);
  httpUnix = path.join(tmpDir, "http.sock");
  ipcUnix = path.join(tmpDir, "ipc.sock");
  const dataDir = path.join(tmpDir, "data");

  daemon = spawn(
    DAEMON_BIN,
    [
      "--data-dir",
      dataDir,
      "--http",
      `127.0.0.1:${httpPort}`,
      "--http-unix",
      httpUnix,
      "--ipc-unix",
      ipcUnix,
    ],
    { stdio: ["ignore", "pipe", "pipe"] },
  );

  await new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("talonsearchd startup timeout")), 5000);
    let out = "";
    daemon?.stdout?.on("data", (chunk: Buffer) => {
      out += chunk.toString("utf8");
      if (out.includes("READY")) {
        clearTimeout(timer);
        resolve();
      }
    });
    daemon?.once("exit", (code) => {
      clearTimeout(timer);
      reject(new Error(`talonsearchd exited early with code ${code}`));
    });
  });
}

describe("talonsearch client transports + hybrid state.shm sync", () => {
  beforeAll(async () => {
    await startDaemon();
  });

  afterAll(() => {
    daemon?.kill("SIGTERM");
    daemon = null;
    if (tmpDir) {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  test("HTTP TCP, HTTP Unix socket, persistent IPC, and hybrid read_only_live native sync", async () => {
    const http = new TalonHttpClient({ baseUrl: `http://127.0.0.1:${httpPort}` });
    const httpUds = new TalonHttpClient({ baseUrl: "http://localhost", unix: httpUnix });

    const health = await http.health();
    expect(health.ok).toBe(true);

    await http.createIndex("articles", {
      schema: {
        stemmer: "english",
        min_infix_len: 2,
        synonyms: [["writeup", "disciplinary"]],
      },
    });

    // Hybrid zero-IPC native reader opens the daemon's exact index directory via state.shm!
    const indexDir = path.join(tmpDir, "data/articles");
    const liveReader = TalonNativeIndex.openReadOnlyLive(LIB_PATH, indexDir);
    const ipc = await TalonIpcClient.connect({ path: ipcUnix });

    try {
      // 1. Upsert batch via HTTP TCP
      const up = await http.upsert("articles", [
        {
          id: 1,
          tenant_id: 7,
          category: "law",
          status: "active",
          year: 2025,
          code: "LAW-001",
          title: "Paid Family Leave",
          body: "State paid family leave insurance benefit program.",
        },
        {
          id: 2,
          tenant_id: 7,
          category: "form",
          status: "active",
          year: 2025,
          code: "MCQUEEN-02",
          title: "Disciplinary Warning Form",
          body: "Formal coaching and disciplinary documentation.",
        },
      ]);
      expect(up.count).toBe(2);

      // 2. Hybrid native reader sees live HTTP writes immediately with zero IPC!
      const nativeHit = liveReader.search("family | leave");
      expect(nativeHit.hits.length).toBe(1);
      expect(nativeHit.hits[0]?.id).toBe(1);

      // 3. Synonym match over HTTP Unix Domain Socket
      const udsHit = await httpUds.search("articles", "writeup");
      expect(udsHit.hits.length).toBe(1);
      expect(udsHit.hits[0]?.id).toBe(2);

      // 4. Infix match over persistent IPC socket
      const ipcHit = await ipc.search("articles", "@(title,code) *ueen*");
      expect(ipcHit.hits.length).toBe(1);
      expect(ipcHit.hits[0]?.id).toBe(2);

      // 5. Compact via HTTP -> live native reader atomically swaps to seg_2 via state.shm!
      const comp = await http.compact("articles");
      expect(comp.meta.doc_count).toBe(2);
      const afterCompact = liveReader.search('"paid family leave"');
      expect(afterCompact.hits[0]?.id).toBe(1);

      // 6. Delete via HTTP -> live native reader immediately stops returning doc 2!
      await http.delete("articles", 2);
      expect(liveReader.search("disciplinary").hits.length).toBe(0);

      // 7. Elysia route helper smoke test (structural typing, zero runtime elysia dependency)
      const routes = new Map<
        string,
        (ctx: { query: Record<string, string | undefined> }) => unknown
      >();
      const postRoutes = new Map<string, (ctx: { body: unknown }) => unknown>();
      const fakeElysia = {
        get(
          route: string,
          handler: (ctx: { query: Record<string, string | undefined> }) => unknown,
        ) {
          routes.set(`GET ${route}`, handler);
          return fakeElysia;
        },
        post(route: string, handler: (ctx: { body: unknown }) => unknown) {
          postRoutes.set(`POST ${route}`, handler);
          return fakeElysia;
        },
      };
      registerTalonRoutes(fakeElysia, liveReader, "/api/search");
      const handler = routes.get("GET /api/search");
      expect(handler).toBeDefined();
      const elysiaRes = (await handler?.({ query: { q: "leave", tenant_id: "7" } })) as {
        hits: { id: number }[];
      };
      expect(elysiaRes.hits[0]?.id).toBe(1);
      const postHandler = postRoutes.get("POST /api/search/documents");
      expect(postHandler).toBeDefined();
    } finally {
      liveReader.close();
      ipc.close();
    }
  });
});

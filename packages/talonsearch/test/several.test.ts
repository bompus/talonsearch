import { afterAll, beforeAll, expect, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

// `POST /search` and `POST /complete` search several indexes as one. What they find is tested in the
// engine, so this is about the request and the answer.
type Answer = {
  hits: { index: string; id: number; doc?: Record<string, unknown> }[];
  total_hits: number;
  completions: string[];
  code: string;
  error: string;
};

let dir = "";
let daemon: ChildProcess;
let base = "";

async function send(method: string, route: string, body?: unknown) {
  const text = body === undefined ? undefined : JSON.stringify(body);
  const res = await fetch(`${base}${route}`, { method, body: text });
  const answer = (await res.json()) as Answer;
  return { status: res.status, ...answer };
}

const search = (body: unknown) => send("POST", "/search", body);

beforeAll(async () => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_several_"));
  const bin = path.resolve(import.meta.dir, "../../../target/release/talonsearchd");
  const args = ["--data-dir", dir, "--http", "127.0.0.1:0", "--slow-ms", "0"];
  daemon = spawn(bin, args, { stdio: ["ignore", "ignore", "pipe"] });
  base = await new Promise<string>((resolve, reject) => {
    let out = "";
    daemon.stderr?.on("data", (chunk: Buffer) => {
      out += chunk.toString("utf8");
      const address = /127\.0\.0\.1:\d+/.exec(out);
      if (address) {
        resolve(`http://${address[0]}`);
      }
    });
    daemon.once("exit", (code) => reject(new Error(`talonsearchd exited with ${code}`)));
  });
  const schema = { fields: { name: "title", shop: "customer" } };
  for (const index of ["y2025", "y2026", "secret"]) {
    await send("POST", `/indexes/${index}`, { schema });
    const docs = [1, 2].map((shop) => ({ id: shop, name: `overtime ${index}`, shop }));
    await send("POST", `/indexes/${index}/documents`, docs);
  }
  await send("POST", "/indexes/other");
});

afterAll(() => {
  daemon.kill();
  fs.rmSync(dir, { recursive: true, force: true });
});

test("finds in the named indexes and says which each hit is from", async () => {
  const found = await search({ indexes: ["y2026", "y2025"], q: "overtime", include_docs: true });
  expect(found.status).toBe(200);
  expect(found.total_hits).toBe(4);
  expect(found.hits.map((h) => [h.index, h.id])).toEqual([
    ["y2026", 1],
    ["y2025", 1],
    ["y2026", 2],
    ["y2025", 2],
  ]);
  expect(found.hits[0]?.doc).toEqual({ id: 1, name: "overtime y2026", shop: 1 });

  const one = await search({ indexes: ["y2025"], q: "overtime", filter: { shop: 2 } });
  expect(one.hits.map((h) => [h.index, h.id])).toEqual([["y2025", 2]]);
  const page = await search({ indexes: ["y2025", "y2026"], q: "*", offset: 1, limit: 2 });
  expect(page.hits.map((h) => [h.index, h.id])).toEqual([
    ["y2026", 1],
    ["y2025", 2],
  ]);
});

test("a filter for one customer holds in every index", async () => {
  const indexes = ["y2025", "y2026"];
  const found = await search({ indexes, q: "overtime", filter: { shop: 1 } });
  expect(found.hits.map((h) => [h.index, h.id])).toEqual([
    ["y2025", 1],
    ["y2026", 1],
  ]);
  const unset = { indexes, q: "overtime", unset_filters: ["shop"] };
  for (const [route, body] of [
    ["/search", unset],
    ["/complete", unset],
    ["/search", { indexes, q: "overtime", filter: { shop: null } }],
  ] as const) {
    const refused = await send("POST", route, body);
    expect(refused.status).toBe(400);
    expect(refused.error).toContain("shop");
  }
});

test("completes and finds similar words from all of them, and from no other", async () => {
  const indexes = ["y2025", "y2026"];
  const all = await send("POST", "/complete", { indexes, q: "y20" });
  expect(all.completions.toSorted()).toEqual(["y2025", "y2026"]);
  expect((await send("POST", "/complete", { indexes, q: "secr" })).completions).toEqual([]);
  const forgiving = await search({ indexes, q: "overtmie", allow_typos: true });
  expect(forgiving.total_hits).toBe(4);
  expect(forgiving).toHaveProperty("similar_words", [{ word: "overtmie", similar: ["overtime"] }]);
});

test("refuses the whole search when one index cannot be searched", async () => {
  const q = "overtime";
  for (const [body, status, code, error] of [
    [{ q }, 400, "invalid_query", "missing `indexes`; expected"],
    [{ q, index: ["y2025"] }, 400, "invalid_query", "did you mean `indexes`?"],
    [{ q, indexes: "y2025" }, 400, "invalid_query", "expected `indexes` to be a list of names"],
    [{ q, indexes: [] }, 400, "invalid_query", "1 to 64 indexes"],
    [{ q, indexes: Array(65).fill("gone") }, 400, "invalid_query", "1 to 64 indexes"],
    [{ q, indexes: ["y2025", "y2025"] }, 400, "invalid_query", "'y2025' is named twice"],
    [{ q, indexes: ["y2025", "other"] }, 400, "invalid_query", "their `fields` differs"],
    [{ q, indexes: ["y2025", "gone"] }, 404, "index_not_found", "'gone' not found"],
    [{ q, indexes: ["y20*"] }, 404, "index_not_found", "'y20*' not found"],
    [{ q, indexes: ["y2025"], limt: 3 }, 400, "invalid_query", "did you mean `limit`?"],
    [["y2025"], 400, "invalid_query", 'expected {"indexes":['],
  ] as const) {
    const refused = await search(body);
    expect([refused.status, refused.code]).toEqual([status, code]);
    expect(refused.error).toContain(error);
    expect(refused.hits).toBeUndefined();
  }
  expect((await send("GET", "/search")).status).toBe(405);
  expect((await send("POST", "/search?limit=3", { q, indexes: ["y2025"] })).status).toBe(400);
  for (const route of ["/search", "/complete"]) {
    const body = '{"indexes":["y2025"],"q":"over","filter":{"shop":1},"filter":{}}';
    const res = await fetch(`${base}${route}`, { method: "POST", body });
    expect(res.status).toBe(400);
    expect(await res.text()).toContain("duplicate field `filter`");
  }
  // A path names one index, and a search there cannot add another.
  expect((await send("POST", "/indexes/y2025,secret/search", { q })).status).toBe(404);
  const inside = await send("POST", "/indexes/y2025/search", { q, indexes: ["secret"] });
  expect(inside.status).toBe(400);
});

test("its times and slow searches are told apart", async () => {
  await search({ indexes: ["y2025", "y2026"], q: "overtime" });
  const metrics = await (await fetch(`${base}/metrics`)).text();
  expect(metrics).toMatch(/talonsearch_search_seconds_count\{index="\*",kind="terms"\} \d/);
  const slow = (await (await fetch(`${base}/slow`)).json()) as { searches: { index: string }[] };
  expect(slow.searches[0]?.index).toBe("y2025,y2026");
});

test("reads no more searches or words than a search can have", async () => {
  const list = (item: string, n: number) => Array(n).fill(item).join(",");
  // Behind the last item is no JSON, which an answer about it would name.
  for (const index of ["other", "y2025"]) {
    const at = `/indexes/${index}`;
    for (const [route, start, code, error] of [
      [`${at}/msearch`, `[${list("{}", 129)}`, "batch_too_large", "maximum of 128"],
      [`${at}/msearch`, `{"requests":[${list("{}", 129)}`, "batch_too_large", "maximum of 128"],
      [
        `${at}/msearch`,
        `[{"exclude_terms":[${list('"a"', 1025)}`,
        "invalid_query",
        "`exclude_terms`",
      ],
      [
        `${at}/search`,
        `{"exclude_terms":[${list('"a"', 1025)}`,
        "invalid_query",
        "`exclude_terms`",
      ],
      [`${at}/search`, `{"query":{"terms":[${list('"a"', 1025)}`, "invalid_query", "`terms`"],
      [`${at}/search`, `{"query":{"needles":[${list('"a"', 1025)}`, "invalid_query", "`needles`"],
    ] as const) {
      const body = `${start}!!${" ".repeat(2048)}`;
      const res = await fetch(`${base}${route}`, { method: "POST", body });
      const refused = (await res.json()) as Answer;
      expect([res.status, refused.code], start.slice(0, 30)).toEqual([400, code]);
      expect(refused.error).toContain(error);
    }
    const words = Array(1025).fill("a");
    const together = await search({ indexes: [index], q: "a", exclude_terms: words });
    expect([together.status, together.code]).toEqual([400, "invalid_query"]);
    expect(together.error).toContain("`exclude_terms` has more than 1024 words");
    const most = { requests: Array.from({ length: 128 }, () => ({ q: "overtime", limit: 1 })) };
    expect((await send("POST", `${at}/msearch`, most)).status).toBe(200);
  }
});

import { afterAll, beforeAll, expect, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createTalonHandler } from "../src/handler.ts";
import { TalonHttpClient } from "../src/http.ts";
import { TalonNativeIndex } from "../src/native.ts";

// That a search can be stopped anywhere is tested in the engine. This is about the limit in each interface.
const LIMIT = 20;
const why = (ms: number) => `it took longer than ${ms} ms (\`search_timeout_ms\`)`;
/** Takes five seconds or more here, as each document can have the phrase in many ways and has it in none. */
const slow = `"${"mug ".repeat(200)}tea"~32`;

let dir = "";
let daemon: ChildProcess;
let base = "";
let http: TalonHttpClient;
let index: TalonNativeIndex;

beforeAll(async () => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_timeout_"));
  const body = `tea ${"mug ".repeat(500)}`;
  const docs = Array.from({ length: 6000 }, (_, i) => ({ id: i + 1, body }));
  index = TalonNativeIndex.openOrCreate(path.join(dir, "own"));
  index.upsert(docs);
  index.flush();

  const bin = path.resolve(import.meta.dir, "../../../target/release/talonsearchd");
  const args = ["--data-dir", path.join(dir, "served"), "--http", "127.0.0.1:0", "--slow-ms=1"];
  args.push("--search-timeout-ms", String(LIMIT));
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
  http = new TalonHttpClient({ baseUrl: base });
  for (const name of ["one", "two"]) {
    await fetch(`${base}/indexes/${name}`, { method: "POST" });
    await http.upsert(name, name === "one" ? docs : docs.slice(0, 10));
    await fetch(`${base}/indexes/${name}/flush`, { method: "POST" });
  }
});

afterAll(() => {
  index.close();
  daemon.kill();
  fs.rmSync(dir, { recursive: true, force: true });
});

async function answer(route: string, body?: unknown) {
  const init = body === undefined ? {} : { method: "POST", body: JSON.stringify(body) };
  const res = await fetch(`${base}${route}`, init);
  return { status: res.status, ...((await res.json()) as { code: string; error: string }) };
}

test("the server stops a search on every route, whatever limit it asks for", async () => {
  const stopped = {
    status: 503,
    code: "search_timeout",
    error: expect.stringContaining(why(LIMIT)),
  };
  const more = { q: slow, search_timeout_ms: 60_000 };
  const get = `?q=${encodeURIComponent(slow)}`;
  expect(await answer(`/indexes/one/search${get}`)).toMatchObject(stopped);
  expect(await answer(`/indexes/one/search${get}&search_timeout_ms=0`)).toMatchObject(stopped);
  expect(await answer(`/indexes/one/ids${get}&search_timeout_ms=60000`)).toMatchObject(stopped);
  expect(await answer("/indexes/one/search", more)).toMatchObject(stopped);
  expect(await answer("/search", { ...more, indexes: ["one", "two"] })).toMatchObject(stopped);
  expect(await answer("/indexes/one/msearch", { requests: [{ q: "tea" }, more] })).toMatchObject(
    stopped,
  );
  // The server keeps the last 128 of them, and the next request has as many.
  const { searches } = (await (await fetch(`${base}/slow`)).json()) as {
    searches: { stopped?: boolean; index: string }[];
  };
  expect(searches).toContainEqual(expect.objectContaining({ stopped: true, index: "one,two" }));
  expect(searches).toContainEqual(expect.objectContaining({ stopped: true, index: "one" }));
  // One of them alone takes less than the limit.
  const requests = Array.from({ length: 128 }, () => ({ q: `"${"mug ".repeat(120)}tea"` }));
  const started = performance.now();
  expect(await answer("/indexes/one/msearch", { requests })).toMatchObject(stopped);
  expect(performance.now() - started).toBeLessThan(2000);
  const less = { ...more, search_timeout_ms: 3 };
  expect((await answer("/indexes/one/search", less)).error).toContain(why(3));
  await expect(http.search("one", slow)).rejects.toMatchObject({ code: "search_timeout" });
  await expect(http.searchIds("one", slow)).rejects.toMatchObject({ code: "search_timeout" });
  expect(await answer("/indexes/one/search?q=tea&search_timeout_ms=soon")).toMatchObject({
    status: 400,
    error: expect.stringContaining("expected whole milliseconds"),
  });
  // Others go on, with any limit.
  for (const search_timeout_ms of [undefined, 0, 1000]) {
    const opts = search_timeout_ms === undefined ? {} : { search_timeout_ms };
    expect((await http.search("one", "tea", opts)).hits).toHaveLength(20);
    expect(await http.complete("one", "te", opts)).toEqual(["tea"]);
  }
});

test("an index in the same process throws, and 0 sets no limit", () => {
  const terms = [...Array.from({ length: 200 }, () => "mug"), "tea"];
  const query = { kind: "phrase", terms, slop: 32 } as const;
  const search_timeout_ms = 3;
  const other = { limit: 5, search_timeout_ms };
  for (const ask of [
    () => index.search(slow, { search_timeout_ms }),
    () => index.search(slow, { ...other, highlight: true }),
    () => index.searchStructured({ query, search_timeout_ms }),
    () => index.searchIds(slow, { search_timeout_ms }),
    () => index.msearch([{ q: "tea" }, { q: slow, search_timeout_ms }]),
    () => TalonNativeIndex.searchIndexes({ a: index, b: index }, slow, { search_timeout_ms }),
  ]) {
    expect(ask).toThrow(why(3));
    expect(ask).toThrow(expect.objectContaining({ code: "search_timeout" }));
  }
  // Without the option too, over the call that has no JSON.
  const stopped = { code: "search_timeout", message: expect.stringContaining(why(2000)) };
  expect(() => index.search(slow)).toThrow(expect.objectContaining(stopped));
  expect(index.search(`"${"mug ".repeat(20)}tea"`, { search_timeout_ms: 0 }).total_hits).toBe(0);
  expect(index.search("tea").hits).toHaveLength(20);
}, 30_000);

test("a search route answers 503 for an index that is busy", async () => {
  const busy = Object.assign(new Error("retry the search"), { code: "index_busy" });
  const handler = createTalonHandler({ search: () => Promise.reject(busy) });
  const res = await handler(new Request("http://x/search?q=tea"));
  expect([res.status, await res.json()]).toMatchObject([503, { code: "index_busy" }]);
});

test("a search route answers 503", async () => {
  for (const handler of [
    createTalonHandler({ search: async (q) => index.search(q, { search_timeout_ms: 3 }) }),
    createTalonHandler({ client: http, index: "one" }),
  ]) {
    const res = await handler(new Request(`http://x/search?q=${encodeURIComponent(slow)}`));
    expect([res.status, await res.json()]).toMatchObject([503, { code: "search_timeout" }]);
  }
  // The limit is not for the visitor to set.
  const own = createTalonHandler({ client: http, index: "one" });
  expect((await own(new Request("http://x/search?q=tea&search_timeout_ms=9000"))).status).toBe(400);
});

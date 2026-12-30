import { afterAll, beforeAll, expect, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { createTalonHandler } from "../src/handler.ts";
import { TalonHttpClient } from "../src/http.ts";
import { readIdsJson } from "../src/ids.ts";
import { TalonNativeIndex } from "../src/native-bun.ts";
import type { IdsOptions, IdsQuery } from "../src/types.ts";
import { addressOf } from "./address.ts";

const BIN = path.resolve(import.meta.dir, "../../../target/release/talonsearchd");
const DOCS = 60_000;

let dir = "";
let address = "";
let base = "";
let daemon: ChildProcess;
let http: TalonHttpClient;
let unix: TalonHttpClient;
let native: TalonNativeIndex;

beforeAll(async () => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_ids_"));
  const sock = path.join(dir, "s.sock");
  const args = ["--data-dir", path.join(dir, "data"), "--http", "127.0.0.1:0"];
  daemon = spawn(BIN, [...args, "--http-unix", sock], { stdio: ["ignore", "ignore", "pipe"] });
  address = await addressOf(daemon);
  base = `http://${address}`;
  http = new TalonHttpClient({ baseUrl: base });
  unix = new TalonHttpClient({ unix: sock });
  const fields = { title: "title", code: "code", tenant_id: "customer" } as const;
  await http.createIndex("a", { schema: { fields } });
  const doc = (i: number) => ({
    id: i * 100_003,
    title: i % 3 === 0 ? "red mug" : "mug",
    code: `c${i}`,
    tenant_id: i % 2,
  });
  await http.upsert(
    "a",
    Array.from({ length: DOCS }, (_, i) => doc(i)),
  );
  native = TalonNativeIndex.openReadOnlyLive(path.join(dir, "data/a"));
});

afterAll(() => {
  native.close();
  daemon.kill("SIGTERM");
  fs.rmSync(dir, { recursive: true, force: true });
});

const idsWhere = (has: (i: number) => boolean): number[] =>
  Array.from({ length: DOCS }, (_, i) => i)
    .filter(has)
    .map((i) => i * 100_003);

test("every client finds all IDs, or as many as it asks for", async () => {
  const cases: [string | IdsQuery, IdsOptions | undefined, number[]][] = [
    ["mug", undefined, idsWhere(() => true)],
    ["red", { filter: { tenant_id: 1 } }, idsWhere((i) => i % 3 === 0 && i % 2 === 1)],
    [{ kind: "prefix", prefix: "re" }, {}, idsWhere((i) => i % 3 === 0)],
    ["mug", { exclude_terms: ["red"] }, idsWhere((i) => i % 3 !== 0)],
    ["mug", { weights: { title: 0, code: 1 } }, []],
    ["nothing", undefined, []],
    ["mug AND (re* OR nothing)", undefined, idsWhere((i) => i % 3 === 0)],
    ["mug red", { default_operator: "and" }, idsWhere((i) => i % 3 === 0)],
    ["mug-red", { default_operator: "and" }, idsWhere((i) => i % 3 === 0)],
    ["mug re", { default_operator: "and", prefix_last_term: true }, idsWhere((i) => i % 3 === 0)],
    ["mug re ", { default_operator: "and", prefix_last_term: true }, []],
    [
      "mug -(re* nothing)",
      { filter: { tenant_id: 1 } },
      idsWhere((i) => i % 3 !== 0 && i % 2 === 1),
    ],
    ['"*ed mu*"', undefined, idsWhere((i) => i % 3 === 0)],
    [
      {
        kind: "combined",
        all: [{ kind: "terms", terms: ["mug"] }],
        none: [{ kind: "prefix", prefix: "re" }],
      },
      undefined,
      idsWhere((i) => i % 3 !== 0),
    ],
  ];
  for (const [query, opts, want] of cases) {
    for (const find of [
      (o?: IdsOptions) => http.searchIds("a", query, o),
      (o?: IdsOptions) => unix.searchIds("a", query, o),
      (o?: IdsOptions) => native.searchIds(query, o),
    ]) {
      const all = await find(opts);
      expect(all.ids).toBeInstanceOf(Float64Array);
      expect(Array.from(all.ids)).toEqual(want);
      expect(all.total_hits).toBe(want.length);
      const few = await find({ ...opts, limit: 5 });
      expect(Array.from(few.ids)).toEqual(want.slice(0, 5));
      expect(few.total_hits).toBe(want.length);
    }
  }
});

test("without a client the answer is JSON", async () => {
  const get = async (query: string) => await fetch(`${base}/indexes/a/ids?${query}`);
  const all = (await (await get("q=red&tenant_id=1")).json()) as { ids: number[] };
  expect(all.ids).toEqual(idsWhere((i) => i % 3 === 0 && i % 2 === 1));
  expect(await (await get("q=mug&limit=2")).json()).toEqual({
    total_hits: DOCS,
    ids: [0, 100_003],
  });
  expect(await (await get("q=mug&limit=0")).json()).toEqual({ total_hits: DOCS, ids: [] });
  for (const [query, said] of [
    ["q=mug&sort=-id", "unknown query parameter `sort`"],
    ["q=mug&limit=-1", "invalid `limit`"],
    ["limit=1", "missing required query parameter `q`"],
  ]) {
    const refused = await get(query!);
    expect(refused.status).toBe(400);
    expect(await refused.text()).toContain(said!);
  }
  const post = await fetch(`${base}/indexes/a/ids`, {
    method: "POST",
    body: JSON.stringify({ q: "mug", offset: 3 }),
  });
  expect([post.status, await post.text()]).toEqual([400, expect.stringContaining("`offset`")]);
});

test("a client with an `Accept` of its own gets the same", async () => {
  for (const name of ["Accept", "accept"]) {
    const own = new TalonHttpClient({ baseUrl: base, headers: { [name]: "application/json" } });
    expect((await own.searchIds("a", "mug", { limit: 2 })).ids).toEqual(
      Float64Array.of(0, 100_003),
    );
  }
});

test("options that would do nothing are refused", async () => {
  const wrong = { sort: "id" } as IdsOptions;
  expect(() => native.searchIds("mug", wrong)).toThrow("searchIds: unknown option `sort`");
  await expect(http.searchIds("a", "mug", wrong)).rejects.toThrow("unknown option `sort`");
  const kinds: IdsQuery[] = [
    { kind: "terms", terms: ["mug"] },
    { kind: "prefix", prefix: "mu" },
  ];
  for (const kind of kinds) {
    const marked = { ...kind, highlight: true };
    expect(() => native.searchIds(marked)).toThrow("`highlight`");
    await expect(http.searchIds("a", marked)).rejects.toThrow("`highlight`");
    expect(native.searchIds(kind).total_hits).toBe(DOCS);
  }
  expect(() => native.searchIds("@titel mug", { strict_syntax: true })).toThrow("`@title`");
  await expect(http.searchIds("a", "@titel mug", { strict_syntax: true })).rejects.toThrow(
    "`@title`",
  );
});

test("a limit that is not a number is refused, as JSON would make it no limit", async () => {
  for (const limit of [NaN, Infinity, -Infinity, -1, 1.5, null as unknown as number]) {
    expect(() => native.searchIds("mug", { limit })).toThrow("`limit` must be a whole number");
    await expect(http.searchIds("a", "mug", { limit })).rejects.toThrow("must be a whole number");
  }
  for (const found of [
    native.searchIds("mug", { limit: 0 }),
    await http.searchIds("a", "mug", { limit: 0 }),
  ]) {
    expect([found.ids.length, found.total_hits]).toEqual([0, DOCS]);
  }
});

/** Asks for all IDs and reads nothing of the answer. */
async function askWithoutReading(): Promise<net.Socket> {
  const socket = net.connect(Number(address.split(":")[1]), "127.0.0.1");
  socket.pause();
  await new Promise<void>((resolve) => socket.once("connect", resolve));
  socket.write("GET /indexes/big/ids?q=* HTTP/1.1\r\nHost: localhost\r\n\r\n");
  return socket;
}

test("clients that do not read keep nobody else waiting", async () => {
  await http.createIndex("big");
  const rows = Array.from({ length: 600_000 }, (_, i) => ({ id: 2 ** 52 + i }));
  await http.upsert("big", rows);
  const sockets = await Promise.all(Array.from({ length: 90 }, askWithoutReading));
  try {
    // The server has 32 workers at most, and 64 large answers under way.
    await Bun.sleep(1_500);
    expect((await http.search("a", "mug")).hits.length).toBe(20);
    await expect(http.searchIds("big", "*")).rejects.toMatchObject({
      status: 503,
      code: "server_busy",
    });
    expect((await http.searchIds("big", "*", { limit: 3 })).ids.length).toBe(3);
  } finally {
    sockets.forEach((s) => s.destroy());
  }
  await Bun.sleep(200);
  const all = await http.searchIds("big", "*");
  expect([all.ids.length, all.ids.at(-1)]).toEqual([600_000, 2 ** 52 + 599_999]);
  // The connection takes further requests after a large answer.
  expect((await unix.searchIds("big", "*")).ids.length).toBe(600_000);
}, 30_000);

test("only reads are sent again over a Unix socket", async () => {
  // It answers the first request of a connection, and closes at the second.
  const got: string[] = [];
  const server = net.createServer((socket) => {
    let count = 0;
    socket.on("data", (data) => {
      got.push(String(data).split(" HTTP")[0]!);
      count += 1;
      if (count === 1) {
        socket.write("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
      } else {
        socket.end();
      }
    });
  });
  const sock = path.join(dir, "again.sock");
  await new Promise<void>((resolve) => server.listen(sock, resolve));
  for (const [call, sent] of [
    [(c: TalonHttpClient) => c.search("a", "x"), 2],
    [(c: TalonHttpClient) => c.createIndex("search"), 1],
    [(c: TalonHttpClient) => c.deleteIndex("complete"), 1],
  ] as const) {
    const client = new TalonHttpClient({ unix: sock });
    await client.health();
    got.length = 0;
    await call(client).catch(() => {});
    expect(got.length, got.join()).toBe(sent);
  }
  server.close();
});

test("an answer that breaks off is an error", async () => {
  const raw = Buffer.from(
    await (
      await fetch(`${base}/indexes/a/ids?q=mug`, {
        headers: { accept: "application/octet-stream" },
      })
    ).arrayBuffer(),
  );
  const server = net.createServer((socket) => {
    socket.once("data", () => {
      const type = "Content-Type: application/octet-stream";
      socket.write(`HTTP/1.1 200 OK\r\n${type}\r\nContent-Length: ${raw.length}\r\n\r\n`);
      socket.end(raw.subarray(0, raw.length / 2 - 4));
    });
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as net.AddressInfo;
  const cut = new TalonHttpClient({ baseUrl: `http://127.0.0.1:${port}` });
  await expect(cut.searchIds("a", "mug")).rejects.toThrow();
  server.close();
});

test("scored searchIds returns Float64Array with descending scores and safe-integer checks", async () => {
  for (const find of [
    () => http.searchIds("a", "red mug", { include_scores: true, limit: 5 }),
    () => unix.searchIds("a", "red mug", { include_scores: true, limit: 5 }),
    () => native.searchIds("red mug", { include_scores: true, limit: 5 }),
  ]) {
    const res = await find();
    expect(res.ids).toBeInstanceOf(Float64Array);
    expect(res.ids.subarray(0, 1).length).toBe(1);
    expect(res.scores?.length).toBe(5);
    expect(res.total_hits).toBe(DOCS);
    for (let i = 1; i < (res.scores?.length ?? 0); i++) {
      expect(res.scores![i - 1]!).toBeGreaterThanOrEqual(res.scores![i]!);
    }
  }

  // Primary `id` filter narrows scored and unscored `searchIds`.
  const narrowed = await http.searchIds("a", "mug", {
    include_scores: true,
    filter: { id: [0, 100_003] },
  });
  expect(narrowed.ids).toBeInstanceOf(Float64Array);
  expect(narrowed.total_hits).toBe(2);
  expect(Array.from(narrowed.ids).sort((a, b) => a - b)).toEqual([0, 100_003]);

  // Empty numeric scored response over HTTP still returns Float64Array(0) with empty scores.
  const emptyScored = await http.searchIds("a", "definitelynotpresentxyz", {
    include_scores: true,
  });
  expect(emptyScored.ids).toBeInstanceOf(Float64Array);
  expect(emptyScored.ids.length).toBe(0);
  expect(emptyScored.scores).toEqual([]);

  // Text-ID scored response returns string[] and preserves stringified large numbers.
  const textScored = readIdsJson<string>({
    total_hits: 2,
    ids: ["9007199254740993", "doc-b"],
    scores: [3.5, 1.2],
  });
  expect(Array.isArray(textScored.ids)).toBe(true);
  expect(textScored.ids).toEqual(["9007199254740993", "doc-b"]);

  // JSON fallback rejects > Number.MAX_SAFE_INTEGER and normalizes safe numeric IDs to Float64Array.
  const ok = readIdsJson<number>({ total_hits: 2, ids: [9007199254740991, 1], scores: [2.5, 1.0] });
  expect(ok.ids).toBeInstanceOf(Float64Array);
  expect(Array.from(ok.ids)).toEqual([9007199254740991, 1]);
  const emptyNumeric = readIdsJson<number>({ total_hits: 0, ids: [], scores: [] }, true);
  expect(emptyNumeric.ids).toBeInstanceOf(Float64Array);
  expect(emptyNumeric.ids.length).toBe(0);
  expect(() =>
    readIdsJson<number>(JSON.parse('{"total_hits":1,"ids":[9007199254740992]}')),
  ).toThrow(RangeError);
  expect(() =>
    readIdsJson<number>(JSON.parse('{"total_hits":1,"ids":[9007199254740993]}')),
  ).toThrow(RangeError);
});

test("a search route does not offer it", async () => {
  const handler = createTalonHandler(native);
  const ask = async (url: string) => await handler(new Request(`http://localhost${url}`));
  const plain = (await (await ask("/search/ids?q=mug")).json()) as object;
  expect(Object.keys(plain)).toEqual(["hits", "total_hits"]);
  expect((await ask("/search?q=mug&ids=true")).status).toBe(400);
});

import { afterAll, beforeAll, expect, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { TalonNativeIndex } from "../src/native.ts";

// A stored document that cannot be read is an error on every route, not `null` or a missing hit.
const dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_damaged_"));
let daemon: ChildProcess | undefined;
let base = "";

/** Eight documents with `mug` in a block that is damaged, and eight with `cup` in a whole one. */
function damagedIndex(name: string, texts: boolean, other?: string) {
  const root = path.join(dir, name);
  const index = TalonNativeIndex.createEmpty<{ id: number | string }>(root, {
    schema: { fields: { id: texts ? "text_id" : "id", tenant_id: "customer", title: "title" } },
  });
  index.upsert(
    Array.from({ length: 16 }, (_, i) => ({
      id: texts ? `k${i + 10}` : i + 1,
      tenant_id: i + 1,
      title: i < 8 ? "mug" : "cup",
    })),
  );
  index.flush();
  index.close();
  const segment = fs
    .readdirSync(root)
    .find((f) => fs.existsSync(path.join(root, f, "docstore.bin")));
  if (other) {
    const place = path.join(root, segment!, other);
    const wrong = fs.readFileSync(place);
    wrong[wrong.length >> 1]! ^= 1;
    fs.writeFileSync(place, wrong);
    return;
  }
  const file = path.join(root, segment!, "docstore.bin");
  const start = fs.readFileSync(path.join(root, segment!, "docstore.idx"));
  const bytes = fs.readFileSync(file);
  bytes.fill(0xff, start.readUInt32LE(8) + 8, start.readUInt32LE(12));
  fs.writeFileSync(file, bytes);
}

beforeAll(async () => {
  damagedIndex("numbers", false);
  damagedIndex("texts", true);
  damagedIndex("words", false, "dict.zst");
  damagedIndex("closed", false, "meta.json");
  damagedIndex("ids", false, "docids.bin");
  damagedIndex("repaired", false, "meta.json");
  const bin = path.resolve(import.meta.dir, "../../../target/release/talonsearchd");
  const args = ["--data-dir", dir, "--http", "127.0.0.1:0"];
  daemon = spawn(bin, args, { stdio: ["ignore", "ignore", "pipe"] });
  base = await new Promise<string>((resolve, reject) => {
    let out = "";
    daemon?.stderr?.on("data", (chunk: Buffer) => {
      out += chunk.toString("utf8");
      const address = /127\.0\.0\.1:\d+/.exec(out);
      if (address) {
        resolve(`http://${address[0]}`);
      }
    });
    daemon?.once("exit", (code) => reject(new Error(`talonsearchd exited with ${code}`)));
  });
});

afterAll(() => {
  daemon?.kill();
  fs.rmSync(dir, { recursive: true, force: true });
});

test("every route says that a document cannot be read", async () => {
  const send = async (route: string, body?: unknown) => {
    const init = body ? { method: "POST", body: JSON.stringify(body) } : {};
    const res = await fetch(`${base}${route}`, init);
    return { status: res.status, text: await res.text() };
  };
  const [numbers, texts] = ["/indexes/numbers", "/indexes/texts"];
  const docs = { include_docs: true };
  for (const [route, body] of [
    [`${numbers}/documents/3`],
    [`${numbers}/documents/get`, { ids: [12, 3] }],
    [`${numbers}/search`, { q: "mug", ...docs }],
    [`${numbers}/search?q=mug&highlight=true`],
    [`${numbers}/msearch`, { requests: [{ q: "cup" }, { q: "mug", ...docs }] }],
    [`${numbers}/complete`, { q: "mu" }],
    ["/search", { indexes: ["numbers"], q: "mug", ...docs }],
    ["/complete", { indexes: ["numbers"], q: "mu" }],
    [`${texts}/documents/k12`],
    [`${texts}/search`, { q: "mug" }],
    [`${texts}/ids`, { q: "mug" }],
  ] as [string, unknown?][]) {
    const { status, text } = await send(route, body);
    expect([status, JSON.parse(text)], route).toMatchObject([
      500,
      {
        ok: false,
        code: "index_damaged",
        error: expect.stringContaining("write the document again"),
      },
    ]);
  }
  for (const [route, body] of [
    [`${numbers}/search`, { q: "mug" }],
    [`${numbers}/ids`, { q: "mug" }],
    [`${numbers}/search`, { q: "cup", ...docs }],
    [`${texts}/ids`, { q: "cup" }],
  ] as const) {
    const { status, text } = await send(route, body);
    expect([status, JSON.parse(text)], route).toMatchObject([200, { total_hits: 8 }]);
  }
});

test("damaged words stop only what needs them, until the index is compacted", async () => {
  const send = async (method: string, route: string, body?: unknown) => {
    const res = await fetch(`${base}/indexes/words${route}`, {
      method,
      body: JSON.stringify(body),
    });
    return [res.status, await res.json()];
  };
  const search = { q: "mug", need_exact_total: true };
  for (const [route, body] of [
    ["/search", search],
    ["/msearch", [search]],
    ["/ids", { q: "mug" }],
    ["/complete", { q: "mu" }],
  ] as const) {
    expect(await send("POST", route, body), route).toMatchObject([
      500,
      { code: "index_damaged", error: expect.stringContaining("dict.zst is damaged") },
    ]);
  }
  expect(await send("GET", "/documents/3")).toMatchObject([200, { title: "mug" }]);
  expect(await send("POST", "/search", { q: "*" })).toMatchObject([200, { total_hits: 16 }]);
  expect(await send("POST", "/compact")).toMatchObject([200, { ok: true }]);
  expect(await send("POST", "/search", search)).toMatchObject([200, { total_hits: 8 }]);
});

test("a compaction that needs damaged IDs says so", async () => {
  const send = async (route: string, body?: unknown) => {
    const init = { method: "POST", body: JSON.stringify(body) };
    const res = await fetch(`${base}/indexes/ids${route}`, init);
    return [res.status, await res.json()];
  };
  expect(await send("/compact")).toMatchObject([
    500,
    { code: "index_damaged", error: expect.stringContaining("docids.bin is damaged") },
  ]);
});

test("an index that cannot be opened is damaged, not missing", async () => {
  const send = async (method: string, route: string, body?: unknown) => {
    const res = await fetch(`${base}${route}`, { method, body: JSON.stringify(body) });
    return [res.status, await res.json()];
  };
  const refused = [
    500,
    { code: "index_damaged", error: expect.stringContaining("meta.json is damaged") },
  ];
  const search = { q: "mug" };
  expect(await send("POST", "/indexes/closed/search", search)).toMatchObject(refused);
  expect(await send("GET", "/indexes/closed/stats")).toMatchObject(refused);
  const both = { indexes: ["words", "closed"], ...search };
  expect(await send("POST", "/search", both)).toMatchObject(refused);
  // To build it again, it has to go first.
  expect(await send("DELETE", "/indexes/closed")).toEqual([200, { ok: true }]);
  expect(await send("POST", "/indexes/closed/search", search)).toMatchObject([404, {}]);
  expect(await send("POST", "/indexes/closed")).toMatchObject([201, {}]);
});

test("a damaged index that another program has repaired and opened is not deleted", async () => {
  const send = async () => {
    const res = await fetch(`${base}/indexes/repaired`, { method: "DELETE" });
    return [res.status, await res.json()];
  };
  const root = path.join(dir, "repaired");
  const segment = fs.readdirSync(root).find((f) => fs.existsSync(path.join(root, f, "meta.json")));
  const place = path.join(root, segment!, "meta.json");
  const right = fs.readFileSync(place);
  right[right.length >> 1]! ^= 1;
  fs.writeFileSync(place, right);
  const index = TalonNativeIndex.open(root);
  try {
    expect(await send()).toMatchObject([503, { code: "index_busy" }]);
    expect(index.getDoc(3)).toMatchObject({ title: "mug" });
    expect(fs.existsSync(path.join(root, "manifest.json"))).toBe(true);
  } finally {
    index.close();
  }
  expect(await send()).toEqual([200, { ok: true }]);
  expect(fs.existsSync(root)).toBe(false);
});

test("the client in the process throws, until the documents are written again", () => {
  fs.cpSync(path.join(dir, "numbers"), path.join(dir, "copy"), { recursive: true });
  const index = TalonNativeIndex.open(path.join(dir, "copy"));
  const calls = [
    () => index.getDoc(3),
    () => index.getDocs([12, 3]),
    () => index.search("mug", { include_docs: true }),
    () => index.complete("mu"),
    () => index.update(3, { title: "new" }),
  ];
  for (const call of calls) {
    expect(call).toThrow("cannot be read");
  }
  expect(index.search("mug").hits.length).toBe(8);
  index.upsert(Array.from({ length: 8 }, (_, i) => ({ id: i + 1, title: "mug" })));
  for (const call of calls) {
    expect(call).not.toThrow();
  }
  index.close();
});

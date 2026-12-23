import { syncFilter } from "../src/batch.ts";
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createTalonHandler } from "../src/handler.ts";
import { TalonHttpClient, type TalonIndex } from "../src/http.ts";
import { TalonNativeIndex } from "../src/native.ts";
import type { AnyDoc, IndexSchema } from "../src/types.ts";

const REPO_ROOT = path.resolve(import.meta.dir, "../../..");
const PORT = 19700 + (process.pid % 1000);

interface Product {
  uuid: string;
  name: string;
  summary?: string;
  details?: string;
  account_id?: number;
  state?: string;
  price?: number;
}

const SCHEMA: IndexSchema = {
  fields: {
    id: "uuid",
    title: "name",
    body: ["summary", "details"],
    tenant_id: "account_id",
    status: "state",
  },
  stored: ["price", "summary", "details"],
  id_type: "string",
};
const MUG: Product = {
  uuid: "0198c7a2-7e5b-7c31-9f64-2f1c0a9b7d11",
  name: "Enamel Mug",
  summary: "Camping mug",
  details: "Holds 350 ml",
  account_id: 7,
  state: "active",
  price: 12.5,
};
const PLATE: Product = {
  uuid: "slug/with space+plus",
  name: "Tin Plate",
  account_id: 8,
  state: "active",
};

let tmpDir = "";
let daemon: ChildProcess | null = null;
let http: TalonHttpClient;

beforeAll(async () => {
  tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_ingest_test_"));
  const sock = path.join(tmpDir, "s.sock");
  daemon = spawn(
    path.join(REPO_ROOT, "target/release/talonsearchd"),
    ["--data-dir", path.join(tmpDir, "data"), "--http", `127.0.0.1:${PORT}`, "--http-unix", sock],
    { stdio: ["ignore", "pipe", "inherit"] },
  );
  await new Promise<void>((resolve, reject) => {
    daemon?.stdout?.on("data", (c: Buffer) => String(c).includes("READY") && resolve());
    daemon?.once("exit", (code) => reject(new Error(`talonsearchd exited with ${code}`)));
  });
  http = new TalonHttpClient({ baseUrl: `http://127.0.0.1:${PORT}` });
});

afterAll(() => {
  daemon?.kill("SIGTERM");
  fs.rmSync(tmpDir, { recursive: true, force: true });
});

/** Runs the same assertions against either transport. */
async function exercise(idx: TalonIndex<Product, string> | TalonNativeIndex<Product, string>) {
  await idx.upsert(MUG);
  await idx.upsert([PLATE]);
  expect(await idx.getDoc(MUG.uuid)).toEqual(MUG);
  expect((await idx.getDocs([PLATE.uuid, "none"])).map((d) => d?.name)).toEqual([
    "Tin Plate",
    undefined,
  ]);

  const hit = (await idx.search("@name mug", { filter: { account_id: 7 }, include_docs: true }))
    .hits[0];
  expect(hit?.id).toBe(MUG.uuid);
  expect(hit?.doc?.price).toBe(12.5);
  // The default-options path must not leak the hashed internal ID.
  expect((await idx.search("plate")).hits[0]?.id).toBe(PLATE.uuid);
  expect((await idx.search("plate", { filter: { state: { not: "active" } } })).hits).toEqual([]);

  expect(await idx.update(MUG.uuid, { state: "sold" })).toEqual({ count: 1, missing: [] });
  expect(await idx.getDoc(MUG.uuid)).toEqual({ ...MUG, state: "sold" });
  expect(await idx.update("none", { state: "sold" })).toEqual({ count: 0, missing: ["none"] });
  expect(
    await idx.update([
      { uuid: PLATE.uuid, price: 4 },
      { uuid: "gone", price: 1 },
    ]),
  ).toEqual({ count: 1, missing: ["gone"] });

  function* rows(n: number): Generator<Product> {
    for (let i = 0; i < n; i++) {
      yield { uuid: `p-${i}`, name: `Item ${i}`, price: i, account_id: 1 };
    }
  }
  expect(await idx.sync(rows(45_000))).toEqual({ written: 45_000, unchanged: 0, deleted: 2 });
  expect(await idx.sync(rows(44_990))).toEqual({ written: 0, unchanged: 44_990, deleted: 10 });
  const scoped = async () => idx.sync(rows(5), { filter: { account_id: 2 } });
  expect(await scoped().catch(String)).toContain("outside this sync's scope");
  expect((await idx.getDoc("p-100"))?.price).toBe(100);

  function* broken(): Generator<Product> {
    yield { uuid: "p-1", name: "Item 1", price: 1, account_id: 1 };
    throw new Error("source failed");
  }
  expect(await (async () => idx.sync(broken()))().catch(String)).toContain("source failed");
  expect(await (async () => idx.sync([]))().catch(String)).toContain("allow_empty");
  expect((await idx.getDoc("p-44989"))?.name).toBe("Item 44989");

  const bad = [MUG, { uuid: "x", nmae: "typo" } as unknown as Product];
  expect(await (async () => idx.upsert(bad))().catch(String)).toContain(
    'document 2 (id "x"): unknown field `nmae`; did you mean `name`?',
  );
  await idx.delete([MUG.uuid, "p-0"]);
  await idx.delete("p-1");
  expect(await idx.getDocs(["p-0", "p-1"])).toEqual([null, null]);
}

describe("mapped documents, update and sync", () => {
  test("over HTTP", async () => {
    await http.createIndex("products", { schema: SCHEMA });
    await exercise(http.index<Product, string>("products"));
  });

  test("over a Unix socket", async () => {
    const uds = new TalonHttpClient({
      baseUrl: "http://localhost",
      unix: path.join(tmpDir, "s.sock"),
    });
    await uds.createIndex("products_uds", { schema: SCHEMA });
    await exercise(uds.index<Product, string>("products_uds"));
  });

  test("in process", async () => {
    using idx = TalonNativeIndex.openOrCreate<Product, string>(path.join(tmpDir, "native"), {
      schema: SCHEMA,
    });
    await exercise(idx);
  }, 30_000);

  test("opens an index from talonsearch.json", () => {
    const config = path.join(tmpDir, "talonsearch.json");
    fs.writeFileSync(
      config,
      '{"data_dir": "embedded", "indexes": {"products": {"fields": {"title": "name"}, "stored": ["price"], "source": {"url": "$X", "table": "t"}}}}',
    );
    using idx = TalonNativeIndex.fromConfig<{ id: number; name: string; price: number }>(
      "products",
      { config },
    );
    idx.upsert({ id: 1, name: "Mug", price: 3 });
    using reader = TalonNativeIndex.fromConfig("products", { config, readOnly: true });
    expect(reader.getDoc(1)).toMatchObject({ name: "Mug", price: 3 });
    expect(() => TalonNativeIndex.fromConfig("nope", { config })).toThrow("it has products");
  });

  test("the ID is checked in the field that the schema names", async () => {
    const schema: IndexSchema = { fields: { id: "sku" }, stored: ["id"] };
    using idx = TalonNativeIndex.openOrCreate<AnyDoc>(path.join(tmpDir, "sku"), { schema });
    // JavaScript has already rounded this number, so it may be the ID of another document.
    const rounded = { sku: Number.MAX_SAFE_INTEGER + 1, title: "Mug" };
    const good = { sku: 1, title: "Cup" };
    for (const write of [
      () => idx.upsert(rounded),
      () => idx.upsert([good, rounded]),
      () => idx.update([rounded]),
      () => idx.sync([good, rounded]),
      () => idx.ingestSegment([good, rounded]),
    ]) {
      expect(write).toThrow("safe integer");
    }
    expect(idx.search("mug | cup").hits).toEqual([]);
    using text = TalonNativeIndex.openOrCreate<AnyDoc, string>(path.join(tmpDir, "sku_text"), {
      schema: { ...schema, id_type: "string" },
    });
    expect(() => text.upsert(rounded)).toThrow("safe integer");

    // A stored field that is called `id` is not an ID.
    const stored = [
      { sku: 1, id: null, title: "Cup" },
      { sku: 2, id: -1.5, title: "Mug" },
    ];
    expect(idx.upsert(stored)).toBe(2);
    expect(idx.getDoc(2)).toEqual({ sku: 2, id: -1.5, title: "Mug" });
    expect(idx.ingestSegment([{ sku: 3, id: null, title: "Jug" }]).doc_count).toBeGreaterThan(0);

    await http.createIndex("sku", { schema });
    expect(await http.upsert("sku", { sku: 1, id: null, title: "Cup" })).toBe(1);
    await http.ingestSegment("sku", [{ sku: 3, id: null, title: "Jug" }]);
    expect(await http.getDoc("sku", 3)).toMatchObject({ title: "Jug" });
    await http.createIndex("plain_id");
    await expect(http.upsert("plain_id", { id: null, title: "Cup" })).rejects.toThrow("null");
  });

  test("async iterables stream over HTTP", async () => {
    await http.createIndex("stream");
    async function* rows() {
      yield { id: 1, title: "one" };
      yield { id: 2, title: "two" };
    }
    expect(await http.upsert("stream", rows())).toBe(2);
  });

  test("a sync whose filter lost its value is refused before anything is sent", async () => {
    const tenant = undefined as unknown as number;
    for (const opts of [
      { filter: { tenant_id: tenant } },
      { filter: {} },
      { filter: { year: { min: tenant } } },
    ]) {
      await expect(http.sync("acl", [{ id: 1, title: "x" }], opts)).rejects.toThrow("filter");
    }
    // In a class, a misspelled getter would go unnoticed and delete every tenant's documents.
    class Scoped {
      allowEmpty = false;
      get filters() {
        return { tenant_id: 7 };
      }
    }
    expect(() => syncFilter(new Scoped())).toThrow("the options must be a plain object");
    for (const tenant_id of [NaN, Infinity, () => 7, Symbol("7"), new Map(), new Date()]) {
      const opts = { filter: { tenant_id } } as object;
      expect(() => syncFilter(opts)).toThrow("has no value");
    }
  });

  test("an ID called `get` and text year bounds work over HTTP", async () => {
    await http.createIndex("odd", {
      schema: { id_type: "string", fields: { year: "made" }, stored: ["price"] },
    });
    const odd = http.index<{ id: string; title: string; made?: string }, string>("odd");
    await odd.upsert({ id: "get", title: "Mug", made: "2024-05-01" });
    expect((await odd.getDoc("get"))?.title).toBe("Mug");
    expect((await odd.update("get", { title: "Cup" })).count).toBe(1);
    const r = await fetch(
      `http://127.0.0.1:${PORT}/indexes/odd/search?q=cup&year_min=2024&year_max=2024`,
    );
    expect(((await r.json()) as { total_hits: number }).total_hits).toBe(1);
  });

  test("raw HTTP: PUT replaces, PATCH updates, GET filters by mapped name", async () => {
    const base = `http://127.0.0.1:${PORT}/indexes/raw`;
    const call = async (method: string, route: string, body?: unknown) => {
      const r = await fetch(`${base}${route}`, {
        method,
        body: body === undefined ? undefined : JSON.stringify(body),
      });
      return [r.status, await r.json()] as [number, Record<string, unknown>];
    };
    await call("POST", "", { schema: SCHEMA });
    expect(await call("PUT", "/documents", [MUG, PLATE])).toEqual([
      200,
      { ok: true, written: 2, unchanged: 0, deleted: 0 },
    ]);
    expect((await call("PUT", "/documents", []))[0]).toBe(400);
    expect((await call("PUT", "/documents", [MUG]))[1]["deleted"]).toBe(1);
    expect((await call("GET", "/search?q=mug&account_id=7&state=active"))[1]["total_hits"]).toBe(1);
    expect((await call("GET", "/search?q=mug&account_id=8"))[1]["total_hits"]).toBe(0);
    expect((await call("GET", "/search?q=mug&nope=8"))[0]).toBe(400);
    expect((await call("PATCH", `/documents/${MUG.uuid}`, { price: 1 }))[0]).toBe(200);
    expect((await call("PATCH", `/documents/${MUG.uuid}`, { uuid: "other", price: 1 }))[0]).toBe(
      400,
    );
    expect((await call("PATCH", "/documents/none", { price: 1 }))[0]).toBe(404);
    expect((await call("POST", "/sync/bogus", []))[1]["code"]).toBe("sync_not_found");
    expect((await call("GET", `/documents/${MUG.uuid}`))[1]["price"]).toBe(1);
  });

  test("a handler's mapped ACL filter cannot be widened or silently dropped", async () => {
    await http.createIndex("acl", { schema: SCHEMA });
    await http.upsert("acl", [MUG, { ...PLATE, name: "Other Mug" }]);
    let session: number | undefined = 7;
    const handler = createTalonHandler(
      { client: http, index: "acl" },
      { filterFields: ["state", "account_id"], authorize: () => ({ account_id: session }) },
    );
    const get = async (qs: string) => {
      const r = await handler(new Request(`http://x/?q=mug${qs}`));
      const body = (await r.json()) as { hits?: { id: string }[] };
      return [r.status, body.hits?.map((h) => h.id)];
    };
    expect(await get("")).toEqual([200, [MUG.uuid]]);
    expect(await get("&account_id=8")).toEqual([200, [MUG.uuid]]);
    expect(await get("&state=sold")).toEqual([200, []]);
    expect((await get("&tenant_id=8"))[0]).toBe(400);
    session = undefined;
    expect((await get(""))[0]).toBe(500);

    // The engine's own names fail closed the same way, and a restriction beside `limit` is refused
    // rather than dropped.
    const missing = undefined as unknown as number;
    for (const decision of [
      { tenant_id: undefined },
      { tenant_id: 7, limit: 10 },
      { filter: undefined, limit: 10 },
      { tenant_ids: [missing] },
    ]) {
      const strict = createTalonHandler(
        { client: http, index: "acl" },
        { authorize: () => decision },
      );
      expect((await strict(new Request("http://x/?q=mug&tenant_id=8"))).status).toBe(500);
    }
  });
});

import { syncFilter } from "../src/batch.ts";
import { afterAll, beforeAll, describe, expect, spyOn, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createTalonHandler } from "../src/handler.ts";
import { TalonHttpClient, type TalonIndex } from "../src/http.ts";
import { resolveNativeLibraryPath as resolveForCompiled } from "../src/native-bun.ts";
import { resolveNativeLibraryPath, TalonNativeIndex } from "../src/native.ts";
import type { AnyDoc, IndexSchema } from "../src/types.ts";
import { addressOf } from "./address.ts";

const REPO_ROOT = path.resolve(import.meta.dir, "../../..");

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
    uuid: "text_id",
    name: "title",
    summary: "text",
    details: "text",
    account_id: "customer",
    state: "filter",
    price: "keep",
  },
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
let base = "";

beforeAll(async () => {
  tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_ingest_test_"));
  const sock = path.join(tmpDir, "s.sock");
  daemon = spawn(
    path.join(REPO_ROOT, "target/release/talonsearchd"),
    ["--data-dir", path.join(tmpDir, "data"), "--http", "127.0.0.1:0", "--http-unix", sock],
    { stdio: ["ignore", "ignore", "pipe"] },
  );
  base = `http://${await addressOf(daemon)}`;
  http = new TalonHttpClient({ baseUrl: base });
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
  const typo = await idx.search("enamle mug", { allow_typos: true });
  expect(typo).toMatchObject({
    hits: [{ id: MUG.uuid }],
    similar_words: [{ word: "enamle", similar: ["enamel"] }],
  });
  expect(await idx.search("enamle mug")).not.toHaveProperty("similar_words");
  // The field is called as the caller calls it.
  const meant = await idx.search("@name Enamle mug", { suggest_spelling: true });
  expect(meant).toMatchObject({ hits: [{ id: MUG.uuid }], did_you_mean: "@name enamel mug" });
  expect(await idx.search("enamle mug")).not.toHaveProperty("did_you_mean");
  const slip = async () => await idx.search("@nme mug", { strict_syntax: true });
  await expect(slip()).rejects.toThrow("did you mean `@name`?");
  expect(await idx.complete("Enamel mu", { filter: { account_id: 7 }, limit: 3 })).toEqual([
    "Enamel mug",
  ]);
  expect(await idx.complete("Enamel mu", { filter: { account_id: 8 } })).toEqual([]);
  const some = await idx.searchIds("mug | plate", { limit: 1 });
  expect([some.ids.length, some.total_hits]).toEqual([1, 2]);
  const both = await idx.searchIds("mug | plate", { filter: { state: "active" } });
  expect(both.ids.toSorted()).toEqual([MUG.uuid, PLATE.uuid]);
  expect(await idx.searchIds("enamle", { allow_typos: true })).toEqual({
    ids: [MUG.uuid],
    total_hits: 1,
    similar_words: [{ word: "enamle", similar: ["enamel"] }],
  });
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
      '{"data_dir": "embedded", "indexes": {"products": {"fields": {"name": "title", "price": "keep"}, "source": {"url": "$X", "table": "t"}}}}',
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

  test("fromConfig readOnly refuses an index from before a field was private", () => {
    const dir = path.join(tmpDir, "private_cfg");
    fs.mkdirSync(dir, { recursive: true });
    const config = path.join(dir, "talonsearch.json");
    const write = (notes: string) =>
      fs.writeFileSync(
        config,
        JSON.stringify({ indexes: { shops: { fields: { name: "title", notes } } } }),
      );
    write("text html");
    TalonNativeIndex.fromConfig("shops", { config }).close();
    const open = () => TalonNativeIndex.fromConfig("shops", { config, readOnly: true });
    for (const space of [" ", "\u0085", "\u00a0"]) {
      write(`private${space}html`);
      expect(open).toThrow("was created before `notes` was `private`");
    }
    fs.rmSync(path.join(dir, "talonsearch-data"), { recursive: true });
    TalonNativeIndex.fromConfig("shops", { config }).close();
    open().close();
  });

  test("fromConfig readOnly enforces require_customer_filter mismatch and recovers after rebuild", () => {
    const dir = path.join(tmpDir, "strict_cfg");
    fs.mkdirSync(dir, { recursive: true });
    const config = path.join(dir, "talonsearch.json");
    const openCfg = {
      data_dir: "embedded",
      indexes: {
        shops: { fields: { name: "title", shop: "customer" } },
      },
    };
    fs.writeFileSync(config, JSON.stringify(openCfg));
    type ShopDoc = { id: number; name: string; shop: number };
    {
      using writer = TalonNativeIndex.fromConfig<ShopDoc>("shops", { config });
      writer.upsert({ id: 1, name: "Mug", shop: 7 });
    }
    const strictCfg = {
      data_dir: "embedded",
      indexes: {
        shops: { fields: { name: "title", shop: "customer" }, require_customer_filter: true },
      },
    };
    fs.writeFileSync(config, JSON.stringify(strictCfg));
    expect(() => TalonNativeIndex.fromConfig("shops", { config, readOnly: true })).toThrow(
      "without `require_customer_filter`",
    );

    // Rebuild index with strict schema and verify readOnly open now succeeds and enforces filtering.
    fs.rmSync(path.join(dir, "embedded", "shops"), { recursive: true, force: true });
    {
      using writer = TalonNativeIndex.fromConfig<ShopDoc>("shops", { config });
      writer.upsert([
        { id: 1, name: "Mug", shop: 7 },
        { id: 2, name: "Mug", shop: 8 },
      ]);
      using reader = TalonNativeIndex.fromConfig<ShopDoc>("shops", { config, readOnly: true });
      expect(() => reader.search("mug")).toThrow("require_customer_filter");
      expect(reader.search("mug", { filter: { shop: 7 } }).hits.map((h) => h.id)).toEqual([1]);
    }

    // Swapped customer/filter field roles must also be rejected on readOnly open until rebuilt.
    const swappedDir = path.join(tmpDir, "swapped_cfg");
    fs.mkdirSync(swappedDir, { recursive: true });
    const swappedConfig = path.join(swappedDir, "talonsearch.json");
    const regionCfg = {
      data_dir: "embedded",
      indexes: {
        items: {
          fields: { name: "title", region: "customer", shop: "filter" },
          require_customer_filter: true,
        },
      },
    };
    fs.writeFileSync(swappedConfig, JSON.stringify(regionCfg));
    {
      using writer = TalonNativeIndex.fromConfig<{
        id: number;
        name: string;
        region: number;
        shop: string;
      }>("items", { config: swappedConfig });
      writer.upsert({ id: 1, name: "Mug", region: 1, shop: "7" });
    }
    const shopCfg = {
      data_dir: "embedded",
      indexes: {
        items: {
          fields: { name: "title", shop: "customer", region: "filter" },
          require_customer_filter: true,
        },
      },
    };
    fs.writeFileSync(swappedConfig, JSON.stringify(shopCfg));
    expect(() =>
      TalonNativeIndex.fromConfig("items", { config: swappedConfig, readOnly: true }),
    ).toThrow("customer field `region`, not `shop`");

    // Rebuild with configured roles: readOnly open succeeds and enforces `shop`.
    fs.rmSync(path.join(swappedDir, "embedded", "items"), { recursive: true, force: true });
    {
      using writer = TalonNativeIndex.fromConfig<{
        id: number;
        name: string;
        shop: number;
        region: string;
      }>("items", { config: swappedConfig });
      writer.upsert([
        { id: 1, name: "Mug", shop: 7, region: "west" },
        { id: 2, name: "Mug", shop: 8, region: "west" },
      ]);
      using reader = TalonNativeIndex.fromConfig("items", {
        config: swappedConfig,
        readOnly: true,
      });
      expect(() => reader.search("mug")).toThrow("`shop`");
      expect(reader.search("mug", { filter: { shop: 7 } }).hits.map((h) => h.id)).toEqual([1]);
    }

    // Malformed non-boolean require_customer_filter values must fail strictly on readOnly open.
    for (const bad of ["true", "false", 1, null]) {
      fs.writeFileSync(
        swappedConfig,
        JSON.stringify({
          data_dir: "embedded",
          indexes: {
            items: {
              fields: { name: "title", shop: "customer", region: "filter" },
              require_customer_filter: bad,
            },
          },
        }),
      );
      expect(() =>
        TalonNativeIndex.fromConfig("items", { config: swappedConfig, readOnly: true }),
      ).toThrow("must be a boolean");
    }
    // Explicit false and omitted require_customer_filter are accepted.
    for (const extra of [{ require_customer_filter: false }, {}]) {
      fs.writeFileSync(
        swappedConfig,
        JSON.stringify({
          data_dir: "embedded",
          indexes: {
            items: {
              fields: { name: "title", shop: "customer", region: "filter" },
              ...extra,
            },
          },
        }),
      );
      using reader = TalonNativeIndex.fromConfig("items", {
        config: swappedConfig,
        readOnly: true,
      });
      expect(reader.search("mug", { filter: { shop: 7 } }).hits.map((h) => h.id)).toEqual([1]);
    }
  });

  test("TALONSEARCH_LIB_PATH must name a library that exists", () => {
    const before = process.env["TALONSEARCH_LIB_PATH"];
    const missing = path.join(tmpDir, "missing.so");
    try {
      for (const resolve of [resolveNativeLibraryPath, resolveForCompiled]) {
        process.env["TALONSEARCH_LIB_PATH"] = missing;
        expect(() => resolve()).toThrow(
          `TALONSEARCH_LIB_PATH names a file that does not exist: ${missing}`,
        );
        expect(resolve("given.so")).toBe("given.so");
        process.env["TALONSEARCH_LIB_PATH"] = "";
        expect(resolve()).toContain("talonsearch_ffi");
      }
    } finally {
      if (before === undefined) {
        delete process.env["TALONSEARCH_LIB_PATH"];
      } else {
        process.env["TALONSEARCH_LIB_PATH"] = before;
      }
    }
  });

  test("the ID is checked in the field that the schema names", async () => {
    const others = { id: "keep", title: "title" } as const;
    const schema: IndexSchema = { fields: { sku: "id", ...others } };
    using idx = TalonNativeIndex.openOrCreate<AnyDoc>(path.join(tmpDir, "sku"), { schema });
    // JavaScript has already rounded this number, so it may be the ID of another document.
    const rounded = { sku: Number.MAX_SAFE_INTEGER + 1, title: "Mug" };
    const good = { sku: 1, title: "Cup" };
    for (const write of [
      () => idx.upsert(rounded),
      () => idx.upsert([good, rounded]),
      () => idx.update([rounded]),
      () => idx.sync([good, rounded]),
    ]) {
      expect(write).toThrow("safe integer");
    }
    expect(idx.search("mug | cup").hits).toEqual([]);
    using text = TalonNativeIndex.openOrCreate<AnyDoc, string>(path.join(tmpDir, "sku_text"), {
      schema: { fields: { sku: "text_id", ...others } },
    });
    expect(() => text.upsert(rounded)).toThrow("safe integer");

    // A field that is called `id` need not be the ID.
    const kept = [
      { sku: 1, id: null, title: "Cup" },
      { sku: 2, id: -1.5, title: "Mug" },
    ];
    expect(idx.upsert(kept)).toBe(2);
    expect(idx.getDoc(2)).toEqual({ sku: 2, id: -1.5, title: "Mug" });
    expect(idx.upsert([{ sku: 3, id: null, title: "Jug" }])).toBe(1);

    await http.createIndex("sku", { schema });
    expect(await http.upsert("sku", { sku: 1, id: null, title: "Cup" })).toBe(1);
    await http.upsert("sku", [{ sku: 3, id: null, title: "Jug" }]);
    expect(await http.getDoc("sku", 3)).toMatchObject({ title: "Jug" });
    await http.createIndex("plain_id");
    await expect(http.upsert("plain_id", { id: null, title: "Cup" })).rejects.toThrow("null");
  });

  test("over HTTP the server refuses an ID that JavaScript may have rounded", async () => {
    const max = Number.MAX_SAFE_INTEGER;
    const rounded = { sku: max + 1, title: "Mug" };
    const good = { sku: max, title: "Cup" };
    const socket = new TalonHttpClient({ unix: path.join(tmpDir, "s.sock") });
    for (const [index, word] of [
      ["big", "id"],
      ["big_text", "text_id"],
    ] as const) {
      await http.createIndex(index, { schema: { fields: { sku: word, title: "title" } } });
    }
    const named = `\`sku\` ${max + 1} is beyond ${max}`;
    for (const client of [http, socket]) {
      for (const index of ["big", "big_text"]) {
        for (const write of [
          () => client.upsert(index, rounded),
          () => client.upsert(index, [good, rounded]),
          () => client.upsert(index, { ...rounded, sku: 1e300 }),
          () => client.update(index, [rounded]),
          () => client.update(index, String(max + 1), rounded),
          () => client.sync(index, [good, rounded]),
        ]) {
          await expect(write()).rejects.toThrow("JavaScript may have rounded it; use text IDs");
        }
        await expect(client.upsert(index, [good, rounded])).rejects.toThrow(named);
        expect((await client.stats(index)).documents).toBe(0);
      }
    }
    // Text is exact, and so is the largest number.
    expect(await http.upsert("big", [good, { sku: "9007199254740993", title: "Jug" }])).toBe(2);
    expect(await http.getDoc("big", "9007199254740993")).toMatchObject({ title: "Jug" });
    expect(await http.delete("big", ["9007199254740993", max])).toBe(2);

    // Other programs keep all 64 bits, unless they say that their numbers are JavaScript's.
    await http.createIndex("big_plain");
    for (const [index, id] of [
      ["big", "sku"],
      ["big_plain", "id"],
    ] as const) {
      const send = async (type: string, method: string, route: string, body: string) => {
        const url = `${base}/indexes/${index}/documents${route}`;
        const r = await fetch(url, { method, body, headers: { "content-type": type } });
        return [r.status, await r.text()] as const;
      };
      const doc = `{"${id}":18446744073709551615,"title":"Pan"}`;
      const ids = '{"ids":[18446744073709551615]}';
      for (const [method, route, body] of [
        ["POST", "", doc],
        ["POST", "", `[${doc}]`],
        ["PUT", "", `[${doc}]`],
        ["PATCH", "", `[${doc}]`],
        ["PATCH", "/18446744073709551615", doc],
        ["POST", "/get", ids],
        ["DELETE", "", ids],
      ] as const) {
        const js = await send("application/json; numbers=javascript", method, route, body);
        expect(js).toEqual([400, expect.stringContaining("18446744073709551615 is beyond")]);
        const [status, text] = await send("application/json", method, route, body);
        expect([method, route, status, text]).toEqual([method, route, 200, text]);
      }
    }
  });

  test("a rounded number is no value of a field, wherever it comes in", async () => {
    // Another one than was meant, which some document has.
    const rounded = Number("9007199254740993");
    const schema: IndexSchema = { fields: { title: "title", brand: "filter" } };
    const doc = { id: 1, title: "Mug", brand: "9007199254740992" };
    const index = TalonNativeIndex.createEmpty<AnyDoc>(path.join(tmpDir, "rounded"), { schema });
    index.upsert(doc);
    await http.createIndex("rounded", { schema });
    await http.upsert("rounded", doc);
    const sync = { filter: { brand: rounded }, allowEmpty: true };
    for (const write of [
      () => index.sync([], sync),
      () => index.update({ id: 1, brand: rounded }),
      () => index.upsert({ id: 2, brand: rounded }),
      () => index.searchIds("*", { filter: { brand: rounded } }),
      () => TalonNativeIndex.searchIndexes({ a: index }, "*", { filter: { brand: rounded } }),
      () => http.sync("rounded", [], sync),
      () => http.update("rounded", [{ id: 1, brand: rounded }]),
      () => http.update("rounded", 1, { brand: rounded }),
    ] as (() => unknown)[]) {
      await expect((async () => await write())()).rejects.toThrow("rounded");
    }
    expect(index.getDoc(1)).toMatchObject(doc);
    expect(await http.getDoc("rounded", 1)).toMatchObject(doc);
    // As text it is exact.
    await http.update("rounded", 1, { brand: "9007199254740993" });
    index.update({ id: 1, brand: "9007199254740993" });
    index.sync([], { filter: { brand: "9007199254740992" }, allowEmpty: true });
    expect(index.getDoc(1)).toMatchObject({ brand: "9007199254740993" });
    index.close();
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
    for (const tenant_id of [NaN, Infinity, () => 7, Symbol("7"), new Map(), new Date(NaN)]) {
      const opts = { filter: { tenant_id } } as object;
      expect(() => syncFilter(opts)).toThrow("has no value");
    }
  });

  test("an ID called `get` works over HTTP", async () => {
    await http.createIndex("odd", {
      schema: { fields: { id: "text_id", title: "title", made: "date" } },
    });
    const odd = http.index<{ id: string; title: string; made?: string }, string>("odd");
    await odd.upsert({ id: "get", title: "Mug", made: "2024-05-01" });
    expect((await odd.getDoc("get"))?.title).toBe("Mug");
    expect((await odd.update("get", { title: "Cup" })).count).toBe(1);
    const r = await fetch(`${base}/indexes/odd/search?q=cup&made=2024-05`);
    expect(((await r.json()) as { total_hits: number }).total_hits).toBe(1);
  });

  test("raw HTTP: PUT replaces, PATCH updates, GET filters by name", async () => {
    const raw = `${base}/indexes/raw`;
    const call = async (method: string, route: string, body?: unknown) => {
      const r = await fetch(`${raw}${route}`, {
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
    const lost = await call("POST", "/sync", { filter: null });
    expect([lost[0], lost[1]["error"]]).toEqual([400, expect.stringContaining("leave it out")]);
    for (const all of [{}, { filter: {} }]) {
      expect((await call("POST", "/sync", all))[0]).toBe(201);
    }
    expect((await call("GET", `/documents/${MUG.uuid}`))[1]["price"]).toBe(1);
  });

  test("a handler's filter cannot be widened or silently dropped", async () => {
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
    const log = spyOn(console, "error").mockImplementation(() => {});
    expect((await get(""))[0]).toBe(500);
    // Only the server knows that `account_id` is the tenant, which cannot be blank.
    session = "" as unknown as number;
    expect((await get(""))[0]).toBe(500);
    const why = "talonsearch/handler: authorize() returned no value for filter field `account_id`";
    expect(log.mock.calls).toEqual([[why], [why]]);
    // A field or a value that the index does not take is authorize's fault, or the caller's.
    const wrong: [object, string][] = [
      [{ accountId: 7 }, "the filter field `accountId`, on which"],
      [{ name: "s3cret" }, "the filter field `name`, on which"],
      [{ account_id: "s3cret" }, "a value for filter field `account_id` that"],
      [{ state: { nit: "s3cret" } }, "a value for filter field `state` that"],
    ];
    const ask = async (options: object, qs: string) => {
      const r = await createTalonHandler(
        { client: http, index: "acl" },
        options,
      )(new Request(`http://x/?q=mug${qs}`));
      return [r.status, await r.text()] as const;
    };
    for (const [decision, reason] of wrong) {
      log.mockClear();
      const [status, said] = await ask({ authorize: () => decision }, "");
      expect([status, said]).toEqual([500, expect.not.stringMatching(/s3cret|accountId|name/)]);
      expect(log.mock.calls).toEqual([[expect.stringContaining(`returned ${reason}`)]]);
      expect(String(log.mock.calls)).not.toContain("s3cret");
    }
    log.mockClear();
    const own = {
      filterFields: ["account_id", "accountId"],
      authorize: () => ({ state: "active" }),
    };
    expect(await ask(own, "&accountId=7")).toEqual([
      400,
      expect.stringContaining("unknown filter field `accountId`; did you mean `account_id`?"),
    ]);
    expect(await ask(own, "&account_id=abc")).toEqual([
      400,
      expect.stringContaining("`account_id` must be a whole number"),
    ]);
    expect(log).not.toHaveBeenCalled();
    log.mockRestore();

    // A restriction beside `limit` is refused rather than dropped.
    const missing = undefined as unknown as number;
    for (const decision of [
      { account_id: 7, limit: 10 },
      { filter: undefined, limit: 10 },
      { account_id: [missing] },
    ]) {
      const strict = createTalonHandler(
        { client: http, index: "acl" },
        { filterFields: ["account_id"], authorize: () => decision },
      );
      expect((await strict(new Request("http://x/?q=mug&account_id=8"))).status).toBe(500);
    }
  });
});

// Filters, counts and sorting by fields of one's own: in this process, over HTTP, and for visitors.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createTalonHandler } from "../src/handler.ts";
import { TalonHttpClient } from "../src/http.ts";
import { TalonNativeIndex } from "../src/native.ts";
import type { AnyDoc, IndexSchema, SearchResponse, SimpleSearchOptions } from "../src/types.ts";

const schema: IndexSchema = {
  fields: {
    title: "title",
    brand: "filter",
    price: "number",
    made: "date",
    sale: "filter",
    team: "filter",
  },
};
const docs = [
  { id: 1, title: "red mug", brand: "Acme", price: 12.5, made: new Date("2026-01-05"), team: "a" },
  { id: 2, title: "blue mug", brand: ["Zed", "Acme"], price: 5, made: "2026-02-01", team: "b" },
  { id: 3, title: "green mug", brand: "Bolt", price: 40, sale: true, team: "a" },
  { id: 4, title: "mug", team: "secret" },
];
const ids = (found: { hits: { id: unknown }[] }) => found.hits.map((hit) => hit.id);

describe("fields of one's own", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_own_fields_"));
  let index: TalonNativeIndex<AnyDoc>;
  let server: ChildProcess;
  let client: TalonHttpClient;
  let baseUrl: string;

  beforeAll(async () => {
    index = TalonNativeIndex.createEmpty<AnyDoc>(path.join(dir, "embedded"), { schema });
    index.upsert(docs);
    const bin = path.resolve(import.meta.dir, "../../../target/release/talonsearchd");
    const args = ["--data-dir", path.join(dir, "served"), "--http", "127.0.0.1:0"];
    server = spawn(bin, args, { stdio: ["ignore", "ignore", "pipe"] });
    baseUrl = await new Promise<string>((resolve, reject) => {
      let said = "";
      server.once("exit", (code) => reject(new Error(`talonsearchd exited with ${code}: ${said}`)));
      server.stderr?.on("data", (part) => {
        said += part;
        const url = /http:\/\/[\d.]+:\d+/.exec(said)?.[0];
        if (url) {
          resolve(url);
        }
      });
    });
    client = new TalonHttpClient({ baseUrl });
    await client.createIndex("goods", { schema });
    await client.upsert("goods", docs);
  });

  afterAll(() => {
    index.close();
    server.kill();
    fs.rmSync(dir, { recursive: true, force: true });
  });

  /** The answer, which is the same in this process and from the server. */
  const search = async (q: string, opts: SimpleSearchOptions) => {
    const found = index.search(q, opts);
    expect(await client.search<AnyDoc>("goods", q, opts)).toEqual(found);
    return found;
  };

  test("typed_words_first ranks the form that was typed first", async () => {
    const forms = [
      { id: 1, title: "jumps" },
      { id: 2, title: "jumping" },
    ];
    const typed: IndexSchema = { typed_words_first: true };
    const embedded = TalonNativeIndex.createEmpty<AnyDoc>(path.join(dir, "typed_first"), {
      schema: typed,
    });
    try {
      await client.createIndex("typed", { schema: typed });
      embedded.upsert(forms);
      await client.upsert("typed", forms);
      for (const [q, wanted] of [
        ["jumps", [1, 2]],
        ["Jumping", [2, 1]],
      ] as const) {
        expect(ids(embedded.search(q))).toEqual([...wanted]);
        expect(ids(await client.search("typed", q))).toEqual([...wanted]);
      }
      const off = { typed_words_first: false };
      const query = { kind: "terms" as const, terms: ["jumping"] };
      const get = await fetch(`${baseUrl}/indexes/typed/search?q=jumping&typed_words_first=0`);
      for (const found of [
        embedded.search("jumping", off),
        embedded.searchStructured({ query, ...off }),
        await client.search("typed", "jumping", off),
        (await client.msearch("typed", [{ q: "jumping", ...off }])).results[0],
        await get.json(),
      ]) {
        const { hits } = found as SearchResponse<AnyDoc>;
        expect(hits.map((hit) => hit.id)).toEqual([1, 2]);
        expect(hits[0]?.score).toBe(hits[1]?.score as number);
      }
      const on = { typed_words_first: true };
      expect(ids(embedded.search("jumping", on))).toEqual([2, 1]);
      const why = /make the index again with .*typed_words_first/;
      expect(() => index.search("mug", on)).toThrow(why);
      await expect(client.search("goods", "mug", on)).rejects.toThrow(why);
    } finally {
      embedded.close();
    }
  });

  test("filter, count and order the hits", async () => {
    for (const [filter, wanted] of [
      [{ price: { min: 5, max: 20 } }, [1, 2]],
      [{ brand: "Acme" }, [1, 2]],
      [{ brand: { all: ["Acme", "Zed"] } }, [2]],
      [{ brand: { not: ["Acme"] } }, [3, 4]],
      [{ made: { min: new Date("2026-01-06") } }, [2]],
      [{ made: "2026-01" }, [1]],
      [{ sale: true }, [3]],
      [{ price: { exists: false } }, [4]],
    ] as const) {
      expect(ids(await search("mug", { filter, sort: ["id"] }))).toEqual([...wanted]);
    }
    const found = await search("mug", {
      sort: ["-price"],
      facets: ["brand", { field: "price", buckets: [10, 30] }, { field: "made", every: "month" }],
      filter: { brand: "Acme" },
    });
    expect(ids(found)).toEqual([1, 2]);
    // Also of the brands that the filter leaves out.
    expect(found.facets?.["brand"]).toEqual({
      values: [
        { value: "Acme", count: 2 },
        { value: "Bolt", count: 1 },
        { value: "Zed", count: 1 },
      ],
      left_out: { values: 0, documents: 0 },
      without_value: 1,
    });
    expect(found.facets?.["price"]).toMatchObject({ lowest: 5, highest: 12.5, without_value: 0 });
    expect(found.facets?.["price"]?.ranges?.map((range) => range.count)).toEqual([1, 1, 0]);
    expect(found.facets?.["made"]?.ranges?.[0]).toMatchObject({ count: 1 });
  });

  test("a list that the compiler knows says what a search can ask", async () => {
    const typed = TalonNativeIndex.createEmpty(path.join(dir, "typed"), {
      schema: {
        fields: {
          sku: "text_id code",
          name: { is: "title", weight: 5 },
          brand: "text filter",
          price: "number",
          made: "date",
          shop: "customer",
          image: "keep",
        },
      },
    });
    typed.upsert({
      sku: "m-1",
      name: "Mug",
      brand: "Acme",
      price: 12.5,
      made: "2026-01-05",
      shop: 7,
    });
    const { hits } = typed.search("mug", {
      filter: {
        shop: 7,
        price: { min: 1 },
        brand: ["Acme"],
        made: { max: new Date("2027-01-01") },
      },
      sort: ["-price", "sku"],
      facets: ["brand", { field: "made", every: "year" }],
      weights: { name: 2, sku: 0 },
      include_docs: true,
    });
    const id: string | undefined = hits[0]?.id;
    expect([id, hits[0]?.doc?.price]).toEqual(["m-1", 12.5]);
    // It can stand for an index whose fields are not known.
    const any: TalonNativeIndex<AnyDoc, string> = typed;
    expect(any.search("mug", { filter: { brand: "Acme" } }).total_hits).toBe(1);
    const visitor = createTalonHandler(typed);
    expect((await visitor(new Request("http://shop/?q=mug"))).status).toBe(200);
    for (const wrong of [
      // @ts-expect-error texts have no range
      () => typed.search("mug", { filter: { brand: { min: "a" } } }),
      // @ts-expect-error a title is none to filter by
      () => typed.search("mug", { filter: { name: "Mug" } }),
      // @ts-expect-error no such field
      () => typed.search("mug", { facets: ["prise"] }),
      // @ts-expect-error not to sort by
      () => typed.search("mug", { sort: "-image" }),
      // @ts-expect-error a number
      () => typed.search("mug", { filter: { price: "cheap" } }),
      // @ts-expect-error not searched
      () => typed.search("mug", { weights: { price: 1 } }),
      // @ts-expect-error no such word
      () => TalonNativeIndex.createEmpty(dir, { schema: { fields: { name: "titel" } } }),
    ]) {
      expect(wrong).toThrow();
    }
    // @ts-expect-error the IDs are texts
    expect(typed.getDoc(1)).toBeNull();
    typed.close();
  });

  test("go on after the last hit", async () => {
    const seen: unknown[] = [];
    let after: SimpleSearchOptions["after"];
    for (;;) {
      const page = await search("*", { sort: ["price", "id"], limit: 3, ...(after && { after }) });
      seen.push(...ids(page));
      after = page.next;
      if (!after) {
        break;
      }
    }
    expect(seen).toEqual([2, 1, 3, 4]);

    // Each answer of several searches says it, and none that has no such order.
    const asked = [
      { q: "*", sort: ["price", "id"], limit: 3 },
      { q: "*", sort: ["-id"], limit: 1 },
      { q: "*", limit: 1 },
    ];
    const { results } = index.msearch(asked);
    expect(results.map((found) => found.next)).toEqual([[40, 3], [4], undefined]);
    expect(await client.msearch<AnyDoc>("goods", asked)).toEqual({ results });
    for (const found of [
      index.searchStructured({ query: { kind: "match_all" }, sort: ["id"], limit: 1 }),
      await client.searchStructured("goods", {
        query: { kind: "match_all" },
        sort: ["id"],
        limit: 1,
      }),
    ]) {
      expect(found.next).toEqual([1]);
    }
  });

  test("refuse what does not fit, and numbers that JavaScript has rounded", async () => {
    const rounded = Number.MAX_SAFE_INTEGER + 1;
    for (const [opts, wrong] of [
      [{ sort: ["prise"] }, "`sort` names `prise`"],
      [{ facets: ["title"] }, "`title`"],
      [{ filter: { price: "cheap" } }, "filter `price` must be a number"],
      [{ filter: { price: { min: undefined } } }, "filter `price` takes a value"],
      [{ filter: { price: { min: rounded } } }, "rounded"],
      [{ filter: { brand: rounded } }, "rounded"],
      [{ sort: ["id"], after: [rounded] }, "rounded"],
      [{ sort: "" }, "`sort` names ``"],
      [{ facets: false }, "`facets` must be an array"],
      [{ after: false }, "`after`"],
      [{ exclude_terms: "" }, "expected a sequence"],
      [{ weights: false }, "`weights` must be an object"],
    ] as [SimpleSearchOptions, string][]) {
      expect(() => index.search("mug", opts)).toThrow(wrong);
      await expect(client.search("goods", "mug", opts)).rejects.toThrow(wrong);
    }
    expect(() => index.upsert({ id: 9, price: rounded })).toThrow("rounded");
    await expect(client.upsert("goods", { id: 9, price: rounded })).rejects.toThrow("rounded");
    // As text it is exact.
    expect((await search("mug", { filter: { brand: String(rounded) } })).total_hits).toBe(0);
  });

  test("a rounded number is refused on an index without settings too", () => {
    const plain = TalonNativeIndex.createEmpty(path.join(dir, "plain"));
    const after = [Number.MAX_SAFE_INTEGER + 1];
    expect(() => plain.search("*", { sort: ["id"], after })).toThrow("rounded");
    plain.close();
  });

  test("several indexes are counted and ordered as one", async () => {
    const opts: SimpleSearchOptions = {
      sort: ["price", "id"],
      facets: ["brand"],
      filter: { price: { max: 20 } },
    };
    const both = { first: index, second: index };
    const found = TalonNativeIndex.searchIndexes(both, "mug", opts);
    expect(found.hits.map((hit) => [hit.index, hit.id])).toEqual([
      ["first", 2],
      ["second", 2],
      ["first", 1],
      ["second", 1],
    ]);
    expect(found.facets?.["brand"]?.values?.[0]).toEqual({ value: "Acme", count: 4 });
    const one = TalonNativeIndex.searchIndexes({ goods: index }, "mug", opts);
    expect(await client.searchIndexes<AnyDoc>(["goods"], "mug", opts)).toEqual(one);
    const pages: unknown[] = [];
    for (let last: SimpleSearchOptions["after"]; ;) {
      const page = TalonNativeIndex.searchIndexes(both, "mug", {
        ...opts,
        limit: 1,
        ...(last && { after: last }),
      });
      pages.push(...page.hits.map((hit) => [hit.index, hit.id]));
      last = page.next;
      if (!last) {
        break;
      }
    }
    expect(pages).toEqual(found.hits.map((hit) => [hit.index, hit.id]));
    const after = [1, Number.MAX_SAFE_INTEGER + 1];
    const beyond = () =>
      TalonNativeIndex.searchIndexes(both, "*", { sort: ["price", "id"], after });
    expect(beyond).toThrow("rounded");
  });

  test("a visitor gets only what the application allows", async () => {
    type Answer = SearchResponse<AnyDoc> & { error?: string };
    const ask = async (handler: (req: Request) => Promise<Response>, request: string | object) => {
      const url = "http://shop/search";
      const res = await handler(
        typeof request === "string"
          ? new Request(`${url}?q=mug&${request}`)
          : new Request(url, { method: "POST", body: JSON.stringify({ q: "mug", ...request }) }),
      );
      return { status: res.status, body: (await res.json()) as Answer };
    };
    const closed = createTalonHandler(index);
    for (const request of [
      "facets=brand",
      "sort=price",
      "sort=-price,id",
      { facets: ["brand"] },
      { facets: [{ field: "brand" }] },
      { sort: "price" },
      { filter: { price: 1 } },
      { facets: [{ limit: 1 }] },
      { facets: "brand" },
      { sort: [1] },
      { after: 7 },
    ]) {
      expect((await ask(closed, request)).status).toBe(400);
    }
    expect((await ask(closed, "sort=-id")).body.hits.map((hit) => hit.id)).toEqual([4, 3, 2, 1]);

    const open = createTalonHandler(index, {
      filterFields: ["price"],
      facetFields: ["brand", "team"],
      sortFields: ["price"],
      authorize: () => ({ team: "a" }),
    });
    const asked = { facets: ["brand"], sort: ["price", "id"], filter: { price: { min: 1 } } };
    const { body } = await ask(open, asked);
    expect(ids(body)).toEqual([1, 3]);
    expect(body.facets?.["brand"]?.values?.map((v) => v.value)).toEqual(["Acme", "Bolt"]);
    const first = (await ask(open, { ...asked, limit: 1 })).body;
    const next = await ask(open, { ...asked, after: first.next });
    expect([ids(first), ids(next.body)]).toEqual([[1], [3]]);
    expect(ids((await ask(open, "sort=price&facets=brand")).body)).toEqual([1, 3]);
    // A count ignores the filter on its own field, so it would name the other teams.
    for (const request of [{ facets: ["team"] }, "facets=team", { facets: [{ field: "team" }] }]) {
      const refused = await ask(open, request);
      expect([refused.status, JSON.stringify(refused.body)]).toEqual([
        400,
        expect.not.stringContaining("secret"),
      ]);
    }
    const near = await ask(open, { sort: ["-prize"] });
    expect(near.body.error).toBe("this route does not sort by `prize`; did you mean `price`?");
  });
});

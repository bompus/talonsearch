import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { TalonHttpClient } from "../src/http.ts";
import { TalonNativeIndex } from "../src/native.ts";
import type { AnyDoc, Filter, QueryKind, SimpleSearchOptions } from "../src/types.ts";

let dir = "";
let index: TalonNativeIndex<AnyDoc>;

beforeAll(() => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_options_"));
  const fields = {
    title: "title",
    body: "text",
    category: "filter",
    tenant_id: "customer",
  } as const;
  index = TalonNativeIndex.openOrCreate(path.join(dir, "docs"), { schema: { fields } });
  index.upsert([
    { id: 1, title: "Backpack", body: "A waterproof backpack", category: "outdoor", tenant_id: 7 },
    { id: 2, title: "Mug", body: "An enamel mug", category: "cups", tenant_id: 8 },
  ]);
});

afterAll(() => {
  index.close();
  fs.rmSync(dir, { recursive: true, force: true });
});

describe("options in the wrong place or misspelled", () => {
  test("stop an index from being created, and name the right place", () => {
    const at = path.join(dir, "new");
    const jsonl = path.join(dir, "docs.jsonl");
    fs.writeFileSync(jsonl, `{"id":1,"title":"Mug","price":9}\n`);
    const fields = { fields: { price: "keep" } } as object;
    const place = "unknown option `fields`; write it as { schema: { fields: ... } }";
    expect(() => TalonNativeIndex.openOrCreate(at, fields)).toThrow(`openOrCreate: ${place}`);
    expect(() => TalonNativeIndex.createEmpty(at, fields)).toThrow(`createEmpty: ${place}`);
    expect(() => TalonNativeIndex.buildAndOpen(jsonl, at, fields)).toThrow(place);
    expect(() => TalonNativeIndex.openOrCreate(at, { shema: {} } as object)).toThrow(
      "did you mean `schema`?",
    );
    expect(() => TalonNativeIndex.open(at, { schema: {} } as object)).toThrow(
      "unknown option `schema`; the options are libPath",
    );
    // As a writer it would take the lock of the server it should read beside.
    expect(() => TalonNativeIndex.fromConfig("docs", { read_only: true } as object)).toThrow(
      "did you mean `readOnly`?",
    );
    expect(fs.existsSync(at)).toBe(false);
  });

  test("stop a search, on the binary path and on the JSON path", () => {
    const search = (opts: SimpleSearchOptions) => () => index.search("backpack", opts);
    for (const [wrong, right] of [
      ["facet", "facets"],
      ["need_facets", "facets"],
      ["needFacets", "facets"],
      ["sort_by", "sort"],
      ["field_weights", "weights"],
      ["exact_total", "need_exact_total"],
      ["proximity", "enable_proximity_boost"],
      ["highlight_body", "highlight"],
      ["includeDocs", "include_docs"],
      ["filters", "filter"],
      ["sorts", "sort"],
      ["limt", "limit"],
    ] as const) {
      const message = `search: unknown option \`${wrong}\`; did you mean \`${right}\`?`;
      expect(search({ [wrong]: true })).toThrow(message);
      expect(search({ highlight: true, [wrong]: true })).toThrow(message);
    }
    expect(search({ tenant_id: 7 } as object)).toThrow("a field to filter by goes into `filter`");
    expect(search({ toString: 1 } as object)).toThrow("the options are highlight, limit, offset");
    expect(() => index.msearch([{ q: "mug", facet: true } as { q: string }])).toThrow(
      "did you mean `facets`?",
    );
    const { facets } = index.search("backpack", { limit: 1, facets: ["category"] });
    expect(facets?.["category"]?.values).toEqual([{ value: "outdoor", count: 1 }]);
  });

  test("stop a sync before it can delete anything", async () => {
    const filters = { filters: { tenant_id: 7 } } as object;
    expect(() => index.sync([{ id: 1 }], filters)).toThrow("did you mean `filter`?");
    expect(() => index.sync([], { allow_empty: true } as object)).toThrow(
      "did you mean `allowEmpty`?",
    );
    expect(() => index.sync([{ id: 1 }], { tenant_id: 7 } as object)).toThrow(
      "a field to filter by goes into `filter`",
    );
    expect(index.getDoc(2)?.title).toBe("Mug");

    let requests = 0;
    const client = new TalonHttpClient({
      fetch: (() => {
        requests++;
        return Promise.reject(new Error("no request should be made"));
      }) as unknown as typeof fetch,
    });
    await expect(client.sync("docs", [{ id: 1 }], filters)).rejects.toThrow(
      "did you mean `filter`?",
    );
    expect(requests).toBe(0);
  });
});

test("the HTTP client refuses unknown options before it sends anything", async () => {
  const sent: unknown[] = [];
  const client = new TalonHttpClient({
    fetch: ((_url: string, init: RequestInit) => {
      sent.push(JSON.parse(init.body as string));
      return Promise.resolve(Response.json({ hits: [], total_hits: 0, results: [] }));
    }) as unknown as typeof fetch,
  });
  expect(() => new TalonHttpClient({ base_url: "http://search:7700" } as object)).toThrow(
    "TalonHttpClient: unknown option `base_url`; did you mean `baseUrl`?",
  );
  const facets = { facet: true } as object;
  const right = "search: unknown option `facet`; did you mean `facets`?";
  const query = { kind: "match_all" } as const;
  await expect(client.search("docs", "mug", facets)).rejects.toThrow(right);
  await expect(client.index("docs").search("mug", facets)).rejects.toThrow(right);
  await expect(client.searchStructured("docs", { query, ...facets })).rejects.toThrow(right);
  await expect(client.msearch("docs", [{ q: "mug" }, { q: "mug", ...facets }])).rejects.toThrow(
    right,
  );
  await expect(
    client.msearchIndexes([
      { index: "docs", q: "mug" },
      { index: "docs", q: "mug", ...facets },
    ]),
  ).rejects.toThrow("msearchIndexes: unknown option `facet`; did you mean `facets`?");
  await expect(client.msearchIndexes([{ index: "", q: "mug" }])).rejects.toThrow(
    "msearchIndexes: each request requires a non-empty string `index`",
  );
  await expect(client.search("docs", "mug", { tenant_id: 7 } as object)).rejects.toThrow(
    "a field to filter by goes into `filter`",
  );
  expect(sent).toEqual([]);

  // Over HTTP `query` can be text, and `highlight` can stand beside either kind of query.
  const requests = [
    { q: "mug", facets: ["category"] },
    { query: "mug", highlight: true },
    { query, highlight: true },
  ];
  await client.msearch("docs", requests as { q: string }[]);
  await client.msearchIndexes([
    { index: "docs", q: "mug", facets: ["category"] },
    { index: "other", query, highlight: true },
  ]);
  await client.search("docs", "mug", { limit: 1 });
  expect(sent).toEqual([
    { requests },
    {
      requests: [
        { index: "docs", q: "mug", facets: ["category"] },
        { index: "other", query, highlight: true },
      ],
    },
    { q: "mug", limit: 1 },
  ]);
});

test("an option that is null counts as left out", () => {
  const none = { filter: null, sort: null, highlight: null, snippet_chars: null };
  const opts = { include_docs: true };
  const { hits } = index.search("backpack", { ...none, ...opts } as object);
  expect(hits).toHaveLength(1);
  expect(hits).toEqual(index.search("backpack", opts).hits);
});

test("a member that is not enumerable is refused, as JSON and a spread would lose it", async () => {
  const hide = (key: string, value: unknown, others = {}): object =>
    Object.defineProperty(others, key, { value });
  const query = { kind: "infix", needle: "ackpac" } as const;
  const client = new TalonHttpClient({ baseUrl: "http://127.0.0.1:1" });
  const plain = "must be a plain object";
  // Both the filter among the options, and the customer in the filter.
  const all = [
    hide("filter", { tenant_id: 7 }),
    { filter: hide("tenant_id", 7, { status: "open" }) },
  ] as SimpleSearchOptions[];
  for (const opts of all) {
    expect(() => index.search("mug", opts)).toThrow(plain);
    expect(() => index.search("mug", hide("filter", opts.filter, { include_docs: true }))).toThrow(
      plain,
    );
    const { filter } = opts;
    const isInside = Object.keys(opts).length > 0;
    const item = isInside ? { filter } : hide("filter", filter);
    expect(() => index.searchIds("mug", item)).toThrow(plain);
    expect(() => index.complete("mu", item)).toThrow(plain);
    expect(() => index.sync([], item)).toThrow(plain);
    const structured = Object.defineProperty({ query }, "filter", {
      value: filter,
      enumerable: isInside,
    });
    expect(() => index.searchStructured(structured)).toThrow(plain);
    const typed = Object.defineProperty({ q: "mug" }, "filter", {
      value: filter,
      enumerable: isInside,
    });
    expect(() => index.msearch([typed])).toThrow(plain);
    await expect(client.search("docs", "mug", item)).rejects.toThrow(plain);
  }
  expect(index.search("mug").hits).toHaveLength(1);
});

test("a config has only the indexes that it names", () => {
  const config = path.join(dir, "talonsearch.json");
  fs.writeFileSync(config, JSON.stringify({ data_dir: "data", indexes: { products: {} } }));
  expect(() => TalonNativeIndex.fromConfig("constructor", { config })).toThrow(
    'no index "constructor"',
  );
  expect(fs.existsSync(path.join(dir, "data"))).toBe(false);
});

test("a structured search for part of a word returns snippets", () => {
  const queries: QueryKind[] = [
    { kind: "infix", needle: "ackpac", highlight: true },
    { kind: "infix_terms", needles: ["ackpac"], highlight: true },
  ];
  for (const query of queries) {
    expect(index.searchStructured({ query }).hits[0]?.snippet).toContain("<mark>backpack</mark>");
  }
  // It can stand beside the query too.
  const beside = { query: { kind: "infix", needle: "ackpac" }, highlight: true } as const;
  expect(index.searchStructured(beside).hits[0]?.snippet).toContain("<mark>backpack</mark>");
});

test("a phrase can be cut at its ends, in text and in a structured search", () => {
  const query: QueryKind = {
    kind: "phrase",
    terms: ["namel", "mu"],
    open_start: true,
    open_end: true,
    highlight: true,
  };
  const { hits } = index.searchStructured({ query });
  expect(hits.map((h) => [h.id, h.snippet])).toEqual([[2, "An <mark>enamel mug</mark>"]]);
  const typed = index.search('"*namel mu*"', { strict_syntax: true, highlight: true });
  expect(typed.hits).toEqual(hits);
  expect(index.searchStructured({ query: { ...query, open_end: false } }).hits).toEqual([]);
  expect(() => index.search('"back* pack"', { strict_syntax: true })).toThrow("in quotes, `*`");
});

test("a combined search has phrases, words and patterns together", () => {
  const query: QueryKind = {
    kind: "combined",
    all: [{ kind: "infix", needle: "ackpac" }],
    none: [{ kind: "phrase", terms: ["no", "such", "phrase"] }],
    prefer: [{ kind: "combined", any: [{ kind: "prefix", prefix: "zz" }, { kind: "match_all" }] }],
    highlight: true,
  };
  const [hit] = index.searchStructured({ query, explain: true }).hits;
  expect(hit?.snippet).toContain("<mark>backpack</mark>");
  const parts = hit?.explanation?.parts?.map((p) => [p.part, p.matched, p.score > 0]);
  expect(parts).toEqual([
    ["*ackpac*", true, true],
    ["zz*", false, false],
  ]);
  const left = { ...query, none: query.all ?? [] };
  expect(index.searchStructured({ query: left }).hits).toEqual([]);
  expect(() => index.searchStructured({ query: { kind: "combined" } })).toThrow("needs something");
});

test("objects of a class are refused everywhere, as what they inherit can go unnoticed", async () => {
  class Right {
    q = "mug";
    query = { kind: "match_all" } as const;
    get filter(): object {
      return { tenant_id: 7 };
    }
  }
  class Wrong {
    get filters(): object {
      return { tenant_id: 7 };
    }
  }
  class Tenant {
    get tenant_id(): number {
      return 7;
    }
  }
  const sent: unknown[] = [];
  const client = new TalonHttpClient({
    fetch: ((url: string) => {
      sent.push(url);
      return Promise.resolve(Response.json({ hits: [], results: [], sync_id: "1" }));
    }) as unknown as typeof fetch,
  });
  const at = path.join(dir, "of-a-class");
  const jsonl = path.join(dir, "of-a-class.jsonl");
  fs.writeFileSync(jsonl, '{"id":1}\n');
  const query = { kind: "match_all" } as const;
  const refused = [];
  const bare = Object.assign(Object.create(null) as object, { filter: { tenant_id: 7 } });
  const inheriting = [Object.create({ filters: {} }), Object.create(bare)] as object[];
  for (const given of [new Right(), new Wrong(), ...inheriting]) {
    refused.push(
      () => index.search("mug", given),
      () => index.searchStructured(given as { query: typeof query }),
      () => index.msearch([given as { q: string }]),
      () => index.sync([], given),
      () => client.search("docs", "mug", given),
      () => client.searchStructured("docs", given as { query: typeof query }),
      () => client.msearch("docs", [given as { q: string }]),
      () => client.sync("docs", [], given),
      () => new TalonHttpClient(given),
      () => client.createIndex("docs", given),
      () => client.flush("docs", given),
      () => client.compact("docs", given),
      () => TalonNativeIndex.openOrCreate(at, given),
      () => TalonNativeIndex.createEmpty(at, given),
      () => TalonNativeIndex.buildAndOpen(jsonl, at, given),
      () => TalonNativeIndex.open(at, given),
      () => TalonNativeIndex.openReadOnlyLive(at, given),
      () => TalonNativeIndex.fromConfig("docs", given),
    );
  }
  const filter = new Tenant() as object as Filter;
  const schema = new Wrong() as object;
  refused.push(
    () => client.createIndex("docs", { schema }),
    () => TalonNativeIndex.openOrCreate(at, { schema }),
    () => TalonNativeIndex.createEmpty(at, { schema }),
    () => TalonNativeIndex.buildAndOpen(jsonl, at, { schema }),
    () => index.search("mug", { filter }),
    () => index.searchStructured({ query, filter }),
    () => index.msearch([{ q: "mug", filter }]),
    () => index.sync([], { filter }),
    () => client.search("docs", "mug", { filter }),
    () => client.searchStructured("docs", { query, filter }),
    () => client.msearch("docs", [{ q: "mug", filter }]),
    () => client.sync("docs", [], { filter }),
  );
  for (const call of refused) {
    const answer = (async () => call())();
    await expect(answer, String(call)).rejects.toThrow("must be a plain object");
  }
  expect(sent).toEqual([]);
  expect(fs.existsSync(at)).toBe(false);
  expect(index.search("mug", { filter: { tenant_id: 8 } }).hits).toHaveLength(1);
});

test("signal option is validated and stripped before serializing to native and HTTP engines", async () => {
  const signal = new AbortController().signal;
  expect(index.search("backpack", { signal }).hits).toHaveLength(1);
  expect(index.searchStructured({ query: { kind: "match_all" }, signal }).hits).toHaveLength(2);
  expect(index.msearch([{ q: "mug", signal }]).results).toHaveLength(1);
  expect([...index.searchIds("mug", { signal }).ids]).toEqual([2]);
  expect(index.complete("backp", { signal })).toEqual(["backpack"]);

  const sent: unknown[] = [];
  const client = new TalonHttpClient({
    fetch: ((_url: string, init: RequestInit) => {
      sent.push(JSON.parse(init.body as string));
      return Promise.resolve(
        Response.json({ hits: [], total_hits: 0, results: [], ids: [], completions: [] }),
      );
    }) as unknown as typeof fetch,
  });
  await client.search("docs", "mug", { limit: 1, signal });
  await client.searchStructured("docs", { query: { kind: "match_all" }, signal });
  await client.msearch("docs", [{ q: "mug", signal }]);
  await client.searchIds("docs", "mug", { signal });
  await client.complete("docs", "mu", { signal });
  expect(sent).toEqual([
    { q: "mug", limit: 1 },
    { query: { kind: "match_all" } },
    { requests: [{ q: "mug" }] },
    { q: "mug" },
    { q: "mu" },
  ]);

  const bad = { signal: "not-a-signal" } as unknown as SimpleSearchOptions;
  expect(() => index.search("mug", bad)).toThrow("search: `signal` must be an AbortSignal");
  expect(() => index.searchStructured({ query: { kind: "match_all" }, ...bad })).toThrow(
    "search: `signal` must be an AbortSignal",
  );
  expect(() => index.searchIds("mug", bad)).toThrow("searchIds: `signal` must be an AbortSignal");
  expect(() => index.complete("mu", bad)).toThrow("complete: `signal` must be an AbortSignal");
});

test("nested changing customer getters and hidden members cannot drop customer in search or sync", async () => {
  const makeChanging = () => {
    let reads = 0;
    const branch = {
      category: "outdoor",
      get tenant_id() {
        return ++reads === 1 ? 7 : undefined;
      },
    };
    return {
      filter: { any: [branch] } as Filter,
      get reads() {
        return reads;
      },
    };
  };

  // Native search (fast path limit=20 and JSON path limit=257), searchStructured, msearch, searchIds, complete.
  for (const limit of [20, 257]) {
    const c = makeChanging();
    const res = index.search("backpack", { filter: c.filter, limit });
    expect(res.hits.map((h) => h.id)).toEqual([1]);
    expect(c.reads).toBe(1);
  }
  {
    const c = makeChanging();
    expect(
      index
        .searchStructured({ query: { kind: "match_all" }, filter: c.filter })
        .hits.map((h) => h.id),
    ).toEqual([1]);
    expect(c.reads).toBe(1);
  }
  {
    const c = makeChanging();
    expect(
      index.msearch([{ q: "backpack", filter: c.filter }]).results[0]?.hits.map((h) => h.id),
    ).toEqual([1]);
    expect(c.reads).toBe(1);
  }
  {
    const c = makeChanging();
    expect([...index.searchIds("backpack", { filter: c.filter }).ids]).toEqual([1]);
    expect(c.reads).toBe(1);
  }

  // Native scoped sync: changing getter is read once and keeps tenant_id=7 so tenant 8's doc is untouched.
  const syncIdx = TalonNativeIndex.openOrCreate(path.join(dir, "sync-getter"), {
    schema: {
      fields: { title: "title", category: "filter", tenant_id: "customer" },
    },
  });
  try {
    syncIdx.upsert([
      { id: 1, title: "Alpha", category: "outdoor", tenant_id: 7 },
      { id: 2, title: "Beta", category: "outdoor", tenant_id: 8 },
    ]);
    const c = makeChanging();
    const report = syncIdx.sync([], { filter: c.filter, allowEmpty: true });
    expect(c.reads).toBe(1);
    expect(report.deleted).toBe(1);
    expect(syncIdx.getDoc(1)).toBeNull();
    expect(syncIdx.getDoc(2)?.title).toBe("Beta");

    // Non-enumerable customer inside nested `any` / `all` is rejected before search or sync dispatch.
    const hiddenBranch = Object.defineProperty({ category: "outdoor" }, "tenant_id", {
      value: 7,
      enumerable: false,
    });
    for (const badFilter of [{ any: [hiddenBranch] }, { all: [hiddenBranch] }] as Filter[]) {
      expect(() => syncIdx.search("Beta", { filter: badFilter })).toThrow("must be a plain object");
      expect(() => syncIdx.sync([], { filter: badFilter, allowEmpty: true })).toThrow(
        "must be a plain object",
      );
    }
    expect(syncIdx.getDoc(2)?.title).toBe("Beta");
  } finally {
    syncIdx.close();
  }

  // HTTP client: changing getter in search and sync is read once and serialized with tenant_id=7.
  const sent: unknown[] = [];
  const client = new TalonHttpClient({
    fetch: ((_url: string, init: RequestInit) => {
      sent.push(JSON.parse(init.body as string));
      return Promise.resolve(
        Response.json({
          hits: [],
          total_hits: 0,
          sync_id: "s1",
          written: 0,
          unchanged: 0,
          deleted: 0,
        }),
      );
    }) as unknown as typeof fetch,
  });
  const hcSearch = makeChanging();
  await client.search("docs", "backpack", { filter: hcSearch.filter });
  expect(hcSearch.reads).toBe(1);
  expect(sent[0]).toEqual({
    q: "backpack",
    filter: { any: [{ category: "outdoor", tenant_id: 7 }] },
  });

  const hcSync = makeChanging();
  await client.sync("docs", [], { filter: hcSync.filter, allowEmpty: true });
  expect(hcSync.reads).toBe(1);
  expect(sent[1]).toEqual({
    filter: { any: [{ category: "outdoor", tenant_id: 7 }] },
  });
});

test("array toJSON serializers, getter-backed toJSON, and structured msearch filter: null", async () => {
  // 1. Array with custom toJSON ([7, 8] -> [7]) never widens sync or search to shop 8.
  const narrowedArray = () => Object.assign([7, 8], { toJSON: () => [7] });
  const syncIdx = TalonNativeIndex.openOrCreate(path.join(dir, "sync-array-tojson"), {
    schema: {
      fields: { title: "title", category: "filter", tenant_id: "customer" },
    },
  });
  try {
    syncIdx.upsert([
      { id: 1, title: "Alpha", category: "outdoor", tenant_id: 7 },
      { id: 2, title: "Beta", category: "outdoor", tenant_id: 8 },
    ]);
    const report = syncIdx.sync([], {
      filter: { tenant_id: narrowedArray() } as unknown as Filter,
      allowEmpty: true,
    });
    expect(report.deleted).toBe(1);
    expect(syncIdx.getDoc(1)).toBeNull();
    expect(syncIdx.getDoc(2)?.title).toBe("Beta");
  } finally {
    syncIdx.close();
  }

  // 2. Getter-backed toJSON on customer is read ONCE and uses its first customer value across
  //    native fast search, native JSON search, and HTTP search.
  const makeGetterToJson = () => {
    let lookups = 0;
    const holder = {};
    Object.defineProperty(holder, "toJSON", {
      enumerable: true,
      get() {
        const tenant = ++lookups === 1 ? 7 : 8;
        return () => tenant;
      },
    });
    return {
      filter: { tenant_id: holder } as unknown as Filter,
      get lookups() {
        return lookups;
      },
    };
  };
  for (const limit of [20, 257]) {
    const g = makeGetterToJson();
    expect(index.search("backpack", { filter: g.filter, limit }).hits.map((h) => h.id)).toEqual([
      1,
    ]);
    expect(g.lookups).toBe(1);
  }
  const sent: unknown[] = [];
  const client = new TalonHttpClient({
    fetch: ((_url: string, init: RequestInit) => {
      sent.push(JSON.parse(init.body as string));
      return Promise.resolve(Response.json({ hits: [], total_hits: 0 }));
    }) as unknown as typeof fetch,
  });
  const hg = makeGetterToJson();
  await client.search("docs", "backpack", { filter: hg.filter });
  expect(hg.lookups).toBe(1);
  expect(sent[0]).toEqual({ q: "backpack", filter: { tenant_id: 7 } });

  // 3. Structured match_all with explicit `filter: null` is refused individually AND in native
  //    msearch, while omitting `filter` succeeds.
  const matchAll = { kind: "match_all" } as const;
  expect(index.searchStructured({ query: matchAll }).hits).toHaveLength(2);
  expect(index.msearch([{ query: matchAll }]).results[0]?.hits).toHaveLength(2);
  const nullFilterReq = { query: matchAll, filter: null } as unknown as { query: typeof matchAll };
  expect(() => index.searchStructured(nullFilterReq)).toThrow();
  expect(() => index.msearch([nullFilterReq])).toThrow();

  // 4. Undefined range/operator bounds inside any/all branches are rejected before dispatch so a
  //    branch cannot silently widen `{ price: { min: undefined, max: 5 } }` into `{ price: { max: 5 } }`.
  let branchFetchCalls = 0;
  const branchClient = new TalonHttpClient({
    fetch: (() => {
      branchFetchCalls++;
      return Promise.reject(new Error("fetch must not be called"));
    }) as unknown as typeof fetch,
  });
  for (const badFilter of [
    { any: [{ price: { min: undefined, max: 5 } }] },
    { all: [{ price: { min: undefined, max: 5 } }] },
    { any: [{ price: { min: { toJSON: () => undefined }, max: 5 } }] },
  ] as unknown as Filter[]) {
    expect(() => index.search("backpack", { filter: badFilter })).toThrow(
      "filter `price` has no value",
    );
    expect(() => index.search("backpack", { filter: badFilter, limit: 257 })).toThrow(
      "filter `price` has no value",
    );
    await expect(branchClient.search("docs", "backpack", { filter: badFilter })).rejects.toThrow(
      "filter `price` has no value",
    );
  }
  expect(branchFetchCalls).toBe(0);
});

test("group_by collapses results on native and forwards through HTTP client", async () => {
  const gdir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_group_by_opts_"));
  const gidx = TalonNativeIndex.openOrCreate(path.join(gdir, "docs"), {
    schema: {
      fields: {
        title: "title",
        body: "text",
        page_url: "filter",
      },
    },
  });
  try {
    gidx.upsert([
      { id: 1, title: "Install Guide", body: "install steps", page_url: "/install" },
      { id: 2, title: "Install Docker", body: "install container", page_url: "/install" },
      { id: 3, title: "FAQ", body: "install faq", page_url: "/faq" },
    ]);
    const res = gidx.search("install", {
      group_by: { field: "page_url", limit: 2 },
      include_docs: true,
    });
    expect(res.total_hits).toBe(2);
    expect(res.hits).toHaveLength(2);
    const installHit = res.hits.find((h) => h.doc?.page_url === "/install");
    expect(installHit?.group_total).toBe(2);
    expect(installHit?.group_hits).toHaveLength(1);

    const shorthand = gidx.search("install", { group_by: "page_url" });
    expect(shorthand.total_hits).toBe(2);
    expect(shorthand.hits[0]?.group_hits).toBeUndefined();

    expect(() => gidx.search("install", { groupBy: "page_url" } as object)).toThrow(
      "did you mean `group_by`?",
    );

    const sent: unknown[] = [];
    const client = new TalonHttpClient({
      fetch: ((_url: string, init: RequestInit) => {
        sent.push(JSON.parse(init.body as string));
        return Promise.resolve(Response.json({ hits: [], total_hits: 0 }));
      }) as unknown as typeof fetch,
    });
    await client.search("docs", "install", { group_by: { field: "page_url", limit: 2 } });
    expect(sent).toEqual([{ q: "install", group_by: { field: "page_url", limit: 2 } }]);
  } finally {
    gidx.close();
    fs.rmSync(gdir, { recursive: true, force: true });
  }
});

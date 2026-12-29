import { afterAll, beforeAll, expect, spyOn, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createTalonHandler, type TalonHandlerBackend } from "../src/handler.ts";
import { TalonHttpClient } from "../src/http.ts";
import { TalonNativeIndex as BunNativeIndex } from "../src/native-bun.ts";
import { TalonNativeIndex } from "../src/native.ts";
import type { FieldFilter, IndexSchema, QueryKind, SearchResponse } from "../src/types.ts";

// A filter that names the tenant without a value is refused on every way to the engine. The indexes
// differ in what the tenant is called; "textIds" never takes the binary path of the native clients.
const listed = (tenant: string, id: "id" | "text_id" = "id") => {
  const fields = { id, title: "title", [tenant]: "customer", kind: "filter", state: "filter" };
  return { schema: { fields } as IndexSchema, tenant, hasTextIds: id === "text_id" };
};
const INDEXES = {
  numbers: listed("account_id"),
  textIds: listed("account_id", "text_id"),
  oddName: listed('Mandant "Nº 1"\n'),
  // Every object has something of this name, which is not a filter.
  inherited: listed("constructor"),
  proto: listed("__proto__"),
};
const EMPTY: [string, unknown][] = [
  ["undefined", undefined],
  ["null", null],
  ["NaN", NaN],
  ["an empty string", ""],
  ["a blank string", " "],
  ["a function", () => 7],
  ["[undefined]", [undefined]],
  ["[null]", [null]],
  ["[7, NaN]", [7, NaN]],
  ["['']", [""]],
];
const QUERY: QueryKind = { kind: "terms", terms: ["note"] };

type Filter = Record<string, FieldFilter | undefined> | undefined;
type Call = (filter: Filter) => unknown;
type Found = SearchResponse<object, string | number>;

/** One document of tenant 7 and one of tenant 8. */
const docsOf = (hasTextIds: boolean, tenant: string) =>
  [7, 8].map((t) => ({
    id: hasTextIds ? `${t}` : t,
    title: "note",
    [tenant]: t,
  })) as { id: number }[];

let dir = "";
let daemon: ChildProcess;
let base = "";
let client: TalonHttpClient;
const native: Record<string, TalonNativeIndex[]> = {};

beforeAll(async () => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_tenant_"));
  const bin = path.resolve(import.meta.dir, "../../../target/release/talonsearchd");
  const args = ["--data-dir", path.join(dir, "served"), "--http", "127.0.0.1:0"];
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
  client = new TalonHttpClient({ baseUrl: base });
  // Making an index waits for the disk many times, which a busy one makes long: the server makes its own
  // at once, and in the process the second is a copy of the first.
  const served = Object.entries(INDEXES).map(async ([name, { schema, tenant, hasTextIds }]) => {
    await client.createIndex(name, { schema });
    await client.upsert(name, docsOf(hasTextIds, tenant));
  });
  for (const [name, { schema, tenant, hasTextIds }] of Object.entries(INDEXES)) {
    const [first, second] = [0, 1].map((i) => path.join(dir, `${name}-${i}`)) as [string, string];
    const made = BunNativeIndex.openOrCreate(first, { schema });
    made.upsert(docsOf(hasTextIds, tenant));
    made.close();
    fs.cpSync(first, second, { recursive: true });
    native[name] = [BunNativeIndex.open(first), TalonNativeIndex.open(second)];
  }
  await Promise.all(served);
}, 30_000);

afterAll(() => {
  for (const index of Object.values(native).flat()) {
    index.close();
  }
  daemon.kill();
  fs.rmSync(dir, { recursive: true, force: true });
});

/** Sends JSON as other languages would, without this package's client. */
async function raw(route: string, body: unknown): Promise<unknown> {
  const r = await fetch(`${base}/indexes/${route}`, { method: "POST", body: JSON.stringify(body) });
  return answer(r);
}

async function answer(r: Response): Promise<unknown> {
  const body = (await r.json()) as { error?: string };
  if (!r.ok) {
    expect(r.status).toBe(400);
    throw new Error(body.error);
  }
  return body;
}

function inProcess(name: string): Record<string, Call> {
  const calls: Record<string, Call> = {};
  for (const [i, index] of (native[name] ?? []).entries()) {
    const via = i === 0 ? "Bun" : "Node";
    calls[`${via} search`] = (filter) => index.search("note", { filter });
    calls[`${via} search, JSON path`] = (filter) =>
      index.search("note", { filter, facets: ["kind"] });
    calls[`${via} structured`] = (filter) => index.searchStructured({ query: QUERY, filter });
    calls[`${via} msearch`] = (filter) => index.msearch([{ q: "note" }, { q: "note", filter }]);
    calls[`${via} msearch, structured`] = (filter) => index.msearch([{ query: QUERY, filter }]);
  }
  return calls;
}

function overHttp(name: string): Record<string, Call> {
  return {
    "HTTP search": (filter) => client.search(name, "note", { filter }),
    "HTTP bound search": (filter) => client.index(name).search("note", { filter }),
    "HTTP structured": (filter) => client.searchStructured(name, { query: QUERY, filter }),
    "HTTP msearch": (filter) => client.msearch(name, [{ q: "note" }, { q: "note", filter }]),
  };
}

const syncs = (name: string): Record<string, Call> => ({
  "native sync": (filter) => native[name]?.[0]?.sync([], { filter, allowEmpty: true }),
  "HTTP sync": (filter) => client.sync(name, [], { filter, allowEmpty: true }),
});

const completes = (name: string): Record<string, Call> => ({
  "native complete": (filter) => native[name]?.[0]?.complete("no", { filter }),
  "HTTP complete": (filter) => client.complete(name, "no", { filter }),
  "HTTP bound complete": (filter) => client.index(name).complete("no", { filter }),
  "native searchIds": (filter) => native[name]?.[0]?.searchIds("note", { filter }),
  "HTTP searchIds": (filter) => client.searchIds(name, "note", { filter }),
});

const rawCalls = (name: string): Record<string, Call> => ({
  "raw search": (filter) => raw(`${name}/search`, { q: "note", filter }),
  "raw structured": (filter) => raw(`${name}/search`, { query: QUERY, filter }),
  "raw msearch": (filter) => raw(`${name}/msearch`, { requests: [{ q: "note", filter }] }),
  "raw msearch, list": (filter) => raw(`${name}/msearch`, [{ q: "note", filter }]),
  "raw complete": (filter) => raw(`${name}/complete`, { q: "no", filter }),
  "raw ids": (filter) => raw(`${name}/ids`, { q: "note", filter }),
  "raw sync": (filter) => raw(`${name}/sync`, { filter }),
});

async function refusal(call: () => unknown): Promise<string> {
  try {
    return `not refused: ${JSON.stringify(await call())}`;
  } catch (e) {
    return (e as Error).message;
  }
}

for (const [name, { tenant, hasTextIds }] of Object.entries(INDEXES)) {
  test(`${name}: a tenant without a value is refused in every call`, async () => {
    const wrong: string[] = [];
    let tried = 0;
    for (const [what, value] of EMPTY) {
      const calls = { ...inProcess(name), ...overHttp(name), ...completes(name), ...syncs(name) };
      if ((JSON.stringify(value) as string | undefined) !== undefined) {
        Object.assign(calls, rawCalls(name));
      }
      for (const [label, call] of Object.entries(calls)) {
        tried++;
        // Another filter beside it must not hide the missing one.
        for (const filter of [{ [tenant]: value }, { state: "a", [tenant]: value }] as Filter[]) {
          const said = await refusal(() => call(filter));
          if (!said.includes(`filter \`${tenant}\` has no value`)) {
            wrong.push(`${label}, ${what}: ${said}`);
          }
        }
      }
    }
    expect(wrong).toEqual([]);
    expect(tried).toBeGreaterThan(100);
    // Nothing was deleted by a sync that was refused.
    expect((await client.stats(name)).documents).toBe(2);
    expect(native[name]?.[0]?.stats().documents).toBe(2);
  });

  test(`${name}: a search without the key, an empty list and other empty filters work`, async () => {
    const total = async (call: Call, filter: Filter): Promise<number | undefined> => {
      const r = (await call(filter)) as Found & { results?: Found[] };
      return (r.results?.at(-1) ?? r).total_hits;
    };
    const optional = { state: undefined, kind: undefined };
    for (const [label, call] of Object.entries({ ...inProcess(name), ...overHttp(name) })) {
      for (const [filter, want] of [
        [undefined, 2],
        [{}, 2],
        [optional, 2],
        [{ [tenant]: 7, ...optional }, 1],
        [{ [tenant]: [7], ...optional }, 1],
        [{ [tenant]: [] }, 0],
      ] as [Filter, number][]) {
        expect([label, filter, await total(call, filter)]).toEqual([label, filter, want]);
      }
      // An explicit null is refused for every filter, and a name that the index does not have without one.
      for (const filter of [
        { kind: null },
        { nope: undefined },
        { tenant_id: undefined },
      ] as object[]) {
        const said = await refusal(() => call(filter as Filter));
        expect([label, said]).toEqual([label, expect.stringContaining(Object.keys(filter)[0]!)]);
        expect(said).not.toContain("not refused");
      }
    }
  });

  test(`${name}: GET refuses an empty and a repeated tenant`, async () => {
    const get = (qs: string) => async () =>
      answer(await fetch(`${base}/indexes/${name}/search?q=note&${qs}`));
    const k = encodeURIComponent(tenant);
    const none = `filter \`${tenant}\` has no value`;
    expect(await refusal(get(`${k}=`))).toContain(none);
    expect(await refusal(get(k))).toContain(none);
    const twice = `query parameter \`${tenant}\` is repeated`;
    expect(await refusal(get(`${k}=7&${k}=8`))).toContain(twice);
    expect(await get(`${k}=7`)()).toMatchObject({ total_hits: 1 });
    expect(await refusal(get("state="))).toContain("filter `state` cannot be an empty text");
    expect(await refusal(get("state=a&state=b"))).toContain("`state` is repeated");
  });

  test(`${name}: a search route refuses a caller's tenant without a value`, async () => {
    const index = native[name]![0]!;
    const wrapped: TalonHandlerBackend & { index: unknown } = {
      index,
      search: (q, opts) => index.search(q, opts),
      searchStructured: (request) => index.searchStructured(request),
      complete: (q, opts) => index.complete(q, opts),
    };
    const backends = {
      native: index,
      wrapped,
      http: { client, index: name },
      bound: client.index(name),
    };
    for (const [label, backend] of Object.entries(backends)) {
      const route = createTalonHandler(backend, { filterFields: [tenant, "state"] });
      const get = (qs: string) => async () =>
        answer(await route(new Request(`http://x/?q=note${qs}`)));
      const post = (body: object) => async () =>
        answer(
          await route(new Request("http://x/", { method: "POST", body: JSON.stringify(body) })),
        );
      const k = encodeURIComponent(tenant);
      const filter = { [tenant]: null };
      const said = [
        await refusal(get(`&${k}=`)),
        await refusal(get(`&${k}=%20+`)),
        await refusal(post({ q: "note", filter })),
        await refusal(post({ query: QUERY, filter })),
      ];
      expect(said.filter((s) => !s.includes("has no value"))).toEqual([]);
      expect(await refusal(get(`&${k}=7&${k}=8`))).toContain("is repeated");
      const wrong = await route(new Request(`http://x/?q=note&${k}=abc`));
      expect([label, wrong.status]).toEqual([label, 400]);
      expect([label, await get(`&${k}=7`)()]).toMatchObject([label, { total_hits: 1 }]);
      expect(await get("&state=")()).toMatchObject({ total_hits: 2 });
      // Which fields a caller may filter by is up to the application.
      expect((await route(new Request("http://x/?q=note&kind=a"))).status).toBe(400);
      const other = await refusal(post({ q: "note", filter: { kind: "a" } }));
      expect(other).toContain("this route does not filter by `kind`");

      // What authorize returns replaces the caller's value, also one that a loop would not show.
      const hidden = Object.defineProperty({}, tenant, { value: 7 });
      for (const decision of [{ [tenant]: 7 }, hidden]) {
        const strict = createTalonHandler(backend, {
          filterFields: [tenant],
          authorize: () => decision,
        });
        const url = `http://x/?q=note&${encodeURIComponent(tenant)}=8`;
        const mine = { total_hits: 1, hits: [{ id: hasTextIds ? "7" : 7 }] };
        expect(await answer(await strict(new Request(url)))).toMatchObject(mine);
      }

      // What it returns by mistake is for the log, whether the route searches or completes.
      const log = spyOn(console, "error").mockImplementation(() => {});
      try {
        for (const decision of [
          { [tenant]: "s3cret" },
          { [tenant]: " " },
          { kind: { nit: "s3cret" } },
          { title: "s3cret" },
          { noSuchField: 7 },
        ]) {
          const wrong = createTalonHandler(backend, { authorize: () => decision });
          for (const qs of ["q=note", "q=no&complete=true"]) {
            log.mockClear();
            const res = await wrong(new Request(`http://x/?${qs}`));
            expect([label, qs, decision, res.status, await res.json()]).toEqual([
              label,
              qs,
              decision,
              500,
              { ok: false, code: "internal_error", error: "search backend request failed" },
            ]);
            expect(log.mock.calls).toEqual([[expect.stringContaining("authorize() returned")]]);
            expect(String(log.mock.calls[0])).not.toContain("s3cret");
          }
        }
      } finally {
        log.mockRestore();
      }
    }
  });
}

test("the server is told which of your filter names had no value, and only those", async () => {
  const sent: unknown[] = [];
  const spy = new TalonHttpClient({
    fetch: ((_url: string, init: RequestInit) => {
      sent.push(JSON.parse(init.body as string));
      return Promise.resolve(Response.json({ hits: [], total_hits: 0, results: [] }));
    }) as unknown as typeof fetch,
  });
  const shop = JSON.rawJSON("1704067199.999999999") as unknown as number;
  for (const filter of [{ shop }, { shop, state: undefined }]) {
    for (const limit of [256, 257]) {
      await expect(spy.search("docs", "mug", { filter, limit })).rejects.toThrow("shop");
    }
    await expect(spy.complete("docs", "mu", { filter })).rejects.toThrow("shop");
    await expect(spy.searchIds("docs", "mug", { filter })).rejects.toThrow("shop");
    await expect(spy.searchIndexes(["docs"], "mug", { filter })).rejects.toThrow("shop");
  }
  const filter = { shop: 7, state: undefined, kind: undefined };
  await spy.search("docs", "mug", { filter });
  await spy.msearch("docs", [{ q: "mug" }, { q: "mug", filter: { shop: 7 } }]);
  expect(sent).toEqual([
    { q: "mug", filter: { shop: 7 }, unset_filters: ["state", "kind"] },
    { requests: [{ q: "mug" }, { q: "mug", filter: { shop: 7 } }] },
  ]);
});

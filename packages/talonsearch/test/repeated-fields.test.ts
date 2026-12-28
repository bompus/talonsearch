import { afterAll, beforeAll, expect, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createTalonHandler } from "../src/handler.ts";
import { TalonNativeIndex } from "../src/native.ts";

// JSON can name a field twice, and most readers keep the last value without a word. A program that
// puts its own filter in front of a visitor's text would then search with the visitor's.
const INDEXES = {
  numbers: {
    schema: { fields: { tenant_id: "customer", title: "title" } },
    tenant: "tenant_id",
    title: "title",
  },
  texts: {
    schema: { fields: { id: "text_id", shop: "customer", name: "title", price: "keep" } },
    tenant: "shop",
    title: "name",
  },
};

let dir = "";
let daemon: ChildProcess;
let base = "";

async function send(method: string, route: string, body?: string) {
  const res = await fetch(`${base}${route}`, { method, body });
  return { status: res.status, text: await res.text() };
}

beforeAll(async () => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_repeated_"));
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
  for (const [name, { schema, tenant, title }] of Object.entries(INDEXES)) {
    await send("POST", `/indexes/${name}`, JSON.stringify({ schema }));
    const id = (n: number) => (name === "texts" ? `${n}` : n);
    const docs = [1, 2].map((n) => ({ id: id(n), [title]: "mug", [tenant]: n }));
    const written = await send("POST", `/indexes/${name}/documents`, JSON.stringify(docs));
    expect(written.status).toBe(200);
  }
});

afterAll(() => {
  daemon.kill();
  fs.rmSync(dir, { recursive: true, force: true });
});

/** The method, the route, the body, and the field that is repeated in it. */
function requests(name: keyof typeof INDEXES): [string, string, string, string][] {
  const { tenant: t, title } = INDEXES[name];
  const at = `/indexes/${name}`;
  const id = name === "texts" ? '"1"' : "1";
  const searches: [string, string][] = [
    ['"q":"mug","q":"cup"', "q"],
    [`"q":"mug","filter":{"${t}":1},"filter":{}`, "filter"],
    [`"q":"mug","filter":{"${t}":1,"${t}":2}`, t],
    [
      `"q":"mug","filter":{"${t}":1,"\\u0${t.charCodeAt(0).toString(16).padStart(3, "0")}${t.slice(1)}":2}`,
      t,
    ],
    [`"q":"mug","unset_filters":["${t}"],"unset_filters":[]`, "unset_filters"],
    ['"q":"mug","limit":1,"limit":9', "limit"],
  ];
  const options: [string, string][] = [
    ['"q":"mug","weights":{"title":1,"title":2}', "title"],
    ['"query":{"kind":"terms","terms":["mug"],"terms":["cup"]}', "terms"],
    ['"query":{"kind":"terms","kind":"match_all","terms":["mug"]}', "kind"],
    ['"q":"mug","include_docs":false,"include_docs":true', "include_docs"],
  ];
  const named = (route: string, before: string, after: string) => (s: [string, string]) =>
    ["POST", route, `${before}${s[0]}${after}`, s[1]] as [string, string, string, string];
  return [
    ...[...searches, ...options].map(named(`${at}/search`, "{", "}")),
    ...[...searches, ...options].map(named(`${at}/msearch`, '{"requests":[{"q":"mug"},{', "}]}")),
    ...searches.map(named(`${at}/msearch`, "[{", "}]")),
    ["POST", `${at}/msearch`, '{"requests":[{"q":"mug"}],"requests":[]}', "requests"],
    ["POST", `${at}/msearch`, '{"requests":[{"q":"mug"}],"extra":1,"extra":2}', "extra"],
    [
      "POST",
      `${at}/msearch`,
      `{"filter":{"${t}":1},"requests":[{"q":"mug"}],"filter":{}}`,
      "filter",
    ],
    ...[...searches, ...options.slice(0, 3)].map(named(`${at}/ids`, "{", "}")),
    ...searches.map(named(`${at}/complete`, "{", "}")),
    ...[...searches, ...options].map(named("/search", `{"indexes":["${name}"],`, "}")),
    ...searches.map(named("/complete", "{", `,"indexes":["${name}"]}`)),
    ["POST", `${at}/sync`, `{"filter":{"${t}":1},"filter":{}}`, "filter"],
    ["POST", `${at}/sync`, `{"filter":{"${t}":1,"${t}":2}}`, t],
    ["POST", `${at}/sync/none/commit`, '{"allow_empty":false,"allow_empty":true}', "allow_empty"],
    ["DELETE", `${at}/documents`, `{"ids":[${id}],"ids":[]}`, "ids"],
    ["POST", `${at}/documents/get`, `{"ids":[${id}],"ids":[]}`, "ids"],
    ["PATCH", `${at}/documents`, `{"id":${id},"${title}":"a","${title}":"b"}`, title],
    ["PATCH", `${at}/documents`, `[{"id":${id},"id":2,"${title}":"a"}]`, "id"],
    ["PATCH", `${at}/documents/1`, `{"${t}":1,"${t}":2}`, t],
    ["POST", `${at}/documents`, `{"id":${id},"${t}":1,"${t}":2}`, t],
    ["POST", `${at}/documents`, `[{"id":${id},"${title}":"a"},{"id":${id},"${t}":1,"${t}":2}]`, t],
    ["POST", `${at}/documents`, `{"id":${id}}\n{"id":${id},"${title}":"a","${title}":"b"}`, title],
    ["PUT", `${at}/documents`, `[{"id":${id},"${t}":1,"${t}":2}]`, t],
    ["POST", `${at}/sync/none`, `[{"id":${id},"${t}":1,"${t}":2}]`, t],
    ["POST", `${at}/compact`, '{"threads":1,"threads":2}', "threads"],
    ["POST", `${at}/flush`, '{"threads":1,"threads":2}', "threads"],
    ["POST", "/indexes/new", '{"schema":{"language":"none","language":"german"}}', "language"],
    ["POST", "/indexes/new", '{"schema":{"fields":{"shop":"filter","shop":"customer"}}}', "shop"],
    ["POST", "/indexes/new", '{"schema":{},"schema":{}}', "schema"],
  ];
}

test("refuses a repeated field on every route, by name and with its place", async () => {
  for (const name of Object.keys(INDEXES) as (keyof typeof INDEXES)[]) {
    const all = JSON.stringify({ q: "*", need_exact_total: true, include_docs: true });
    const before = await send("POST", `/indexes/${name}/search`, all);
    for (const [method, route, body, field] of requests(name)) {
      const refused = await send(method, route, body);
      const what = `${method} ${route} ${body}: ${refused.text}`;
      expect(refused.status, what).toBe(400);
      expect(refused.text, what).toContain(`duplicate field \`${field}\``);
      expect(refused.text, what).toMatch(/line \d+ column \d+/);
    }
    expect(await send("POST", `/indexes/${name}/search`, all)).toEqual(before);
  }
  expect((await send("GET", "/indexes/new/stats")).status).toBe(404);
});

test("a search of several indexes names the place in the whole body", async () => {
  const body = '{"indexes":["numbers"],\n"q":"mug",\n"filter":{"tenant_id":1,"tenant_id":2}}';
  expect((await send("POST", "/search", body)).text).toContain("line 3 column 35");
});

test("refuses a repeated filter in a query string", async () => {
  for (const [name, { tenant }] of Object.entries(INDEXES)) {
    for (const route of ["search", "complete"]) {
      const url = `/indexes/${name}/${route}?q=mug&${tenant}=1&${tenant}=2`;
      expect((await send("GET", url)).status, url).toBe(400);
    }
  }
});

test("what a visitor repeats does not widen a search route", async () => {
  const index = TalonNativeIndex.createEmpty(path.join(dir, "route"), {
    schema: { fields: { title: "title", tenant_id: "customer" } },
  });
  index.upsert([1, 2].map((id) => ({ id, title: "mug", tenant_id: id })));
  const seen: unknown[] = [];
  const handler = createTalonHandler(index, {
    maxLimit: 5,
    filterFields: ["tenant_id"],
    authorize: (_req, asked) => {
      seen.push(asked.filter["tenant_id"]);
      return { tenant_id: 1 };
    },
  });
  const ask = async (query: string, body?: string) => {
    const req = new Request(`http://x/${query}`, body ? { method: "POST", body } : {});
    const res = await handler(req);
    return { status: res.status, answer: (await res.json()) as { hits?: { id: number }[] } };
  };
  for (const filter of ['{"tenant_id":1,"tenant_id":2}', '{"tenant_id":2},"filter":{}']) {
    for (const more of ["", ',"complete":false,"limit":1,"limit":99']) {
      const { status, answer } = await ask("", `{"q":"mug","filter":${filter}${more}}`);
      expect([status, answer.hits?.map((h) => h.id)]).toEqual([200, [1]]);
    }
  }
  // JavaScript keeps the last value, so \`authorize\` judges the one that is searched for.
  expect(seen).toEqual([2, 2, undefined, undefined]);
  expect((await ask("?q=mug&tenant_id=1&tenant_id=2")).status).toBe(400);
  const twice = await ask("?q=mug&q=x&tenant_id=2&include_docs=false&include_docs=true");
  expect(twice.answer.hits?.map((h) => Object.keys(h).toSorted())).toEqual([["id", "score"]]);
  index.close();
});

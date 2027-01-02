import { afterAll, beforeAll, describe, expect, spyOn, test } from "bun:test";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { createTalonHandler, createTalonNodeHandler } from "../src/handler.ts";
import { TalonHttpClient } from "../src/http.ts";
import { TalonNativeIndex } from "../src/native.ts";
import type { TalonHandlerOptions } from "../src/handler.ts";
import type { AnyDoc, SearchResponse } from "../src/types.ts";

let tmpDir = "";
let index: TalonNativeIndex<AnyDoc>;

describe("talonsearch/handler (Fetch + Node adapters)", () => {
  beforeAll(() => {
    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_handler_test_"));
    const fields = {
      tenant_id: "customer",
      category: "filter",
      status: "filter",
      code: "code",
      title: "title",
      body: "text",
    } as const;
    index = TalonNativeIndex.createEmpty(path.join(tmpDir, "docs"), { schema: { fields } });
    index.upsert([
      {
        id: 1,
        tenant_id: 7,
        category: "law",
        status: "active",
        code: "LAW-001",
        title: "Paid Family Leave",
        body: "Tenant 7 paid family leave benefit.",
      },
      {
        id: 2,
        tenant_id: 99,
        category: "law",
        status: "active",
        code: "LAW-002",
        title: "Paid Family Leave",
        body: "Tenant 99 confidential paid family leave memo.",
      },
    ]);
  });

  afterAll(() => {
    index.close();
    if (tmpDir) {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  test("GET, POST simple/structured, maxLimit, CORS, and server-enforced authorize ACL", async () => {
    const handler = createTalonHandler(index, {
      maxLimit: 10,
      filterFields: ["tenant_id"],
      facetFields: ["status"],
      corsOrigin: "https://app.example.com",
      authorize(req) {
        const auth = req.headers.get("authorization");
        if (auth === "Bearer deny") {
          return new Response(JSON.stringify({ ok: false, error: "forbidden" }), {
            status: 403,
            headers: { "content-type": "application/json" },
          });
        }
        // Always force tenant_id = 7 regardless of what client passed!
        return { tenant_id: 7 };
      },
    });

    // 1. CORS preflight
    const preflight = await handler(new Request("http://localhost/search", { method: "OPTIONS" }));
    expect(preflight.status).toBe(204);
    expect(preflight.headers.get("access-control-allow-origin")).toBe("https://app.example.com");

    // 2. GET with spoofed tenant_id=99 -> overridden to tenant_id=7 by authorize()
    const getResp = await handler(
      new Request("http://localhost/search?q=family+leave&tenant_id=99&limit=50"),
    );
    expect(getResp.status).toBe(200);
    const getData = (await getResp.json()) as SearchResponse;
    expect(getData.hits.map((h) => h.id)).toEqual([1]);

    // 3. Authorize rejection returns custom 403 Response WITH CORS headers attached
    const denied = await handler(
      new Request("http://localhost/search?q=leave", {
        headers: { authorization: "Bearer deny" },
      }),
    );
    expect(denied.status).toBe(403);
    expect(denied.headers.get("access-control-allow-origin")).toBe("https://app.example.com");

    // 4. POST structured phrase with highlight
    const postResp = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          query: { kind: "phrase", terms: ["family", "leave"], highlight: true },
          filter: { tenant_id: 99 },
          limit: 5,
        }),
      }),
    );
    expect(postResp.status).toBe(200);
    const postData = (await postResp.json()) as SearchResponse;
    expect(postData.hits.length).toBe(1);
    expect(postData.hits[0]?.id).toBe(1);
    expect(postData.hits[0]?.snippet).toContain("<mark>family leave</mark>");

    // 5. Missing q -> 400 with actionable hint
    const badGet = await handler(new Request("http://localhost/search"));
    expect(badGet.status).toBe(400);

    // 6. Invalid filter type returns 400 instead of silently running unfiltered
    const open = createTalonHandler(index, { filterFields: ["tenant_id"] });
    const badGetFilter = await open(
      new Request("http://localhost/search?q=leave&tenant_id=notanumber"),
    );
    expect(badGetFilter.status).toBe(400);
    const badPostFilter = await open(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "leave", filter: { tenant_id: "seven" } }),
      }),
    );
    expect(badPostFilter.status).toBe(400);

    // 7. GET ?highlight=true returns highlighted term snippets
    const snipGet = await handler(new Request("http://localhost/search?q=family&highlight=true"));
    expect(snipGet.status).toBe(200);
    const snipData = (await snipGet.json()) as SearchResponse;
    expect(snipData.hits[0]?.snippet).toContain("<mark>family</mark>");

    // A word with a typo, by GET and by POST with text or structured.
    const typo = { allow_typos: true };
    const terms = { kind: "terms", terms: ["famliy"] };
    for (const request of [
      new Request("http://localhost/search?q=famliy&allow_typos=true"),
      ...[{ q: "famliy" }, { query: terms }].map(
        (q) =>
          new Request("http://localhost/search", {
            method: "POST",
            body: JSON.stringify({ ...q, ...typo }),
          }),
      ),
    ]) {
      expect(await (await handler(request)).json()).toMatchObject({
        hits: [{ id: 1 }],
        similar_words: [{ word: "famliy", similar: ["family"] }],
      });
    }
    // The same as a suggestion, which leaves the search as it is.
    const post = (body: object) =>
      new Request("http://localhost/search", { method: "POST", body: JSON.stringify(body) });
    for (const request of [
      new Request("http://localhost/search?q=famliy&suggest_spelling=true"),
      post({ q: "famliy", suggest_spelling: true }),
      post({ query: terms, suggest_spelling: true }),
    ]) {
      expect(await (await handler(request)).json()).toEqual({
        hits: [],
        total_hits: 0,
        did_you_mean: "family",
      });
    }
    const fuzzy = { query: { kind: "fuzzy", term: "famliy" }, highlight: true };
    expect(await (await handler(post(fuzzy))).json()).toHaveProperty(
      "hits.0.snippet",
      expect.stringMatching(/<mark>family<\/mark>/i),
    );
    const both = await handler(post({ q: "famliy", suggest_spelling: true, ...typo }));
    expect(await both.json()).toMatchObject({ hits: [{ id: 1 }], did_you_mean: "family" });
    // Off changes nothing here, and on is refused, as this index does not know the forms of its words.
    const off = await handler(post({ q: "family", typed_words_first: false }));
    expect(await off.json()).toMatchObject({ hits: [{ id: 1 }], total_hits: 1 });
    const on = await handler(
      new Request("http://localhost/search?q=family&typed_words_first=true"),
    );
    expect([on.status, await on.json()]).toEqual([
      400,
      expect.objectContaining({ error: expect.stringContaining("make the index again") }),
    ]);
    const literal = await handler(new Request("http://localhost/search?q=famliy"));
    expect(await literal.json()).toEqual({ hits: [], total_hits: 0 });

    // Completions, by GET and by POST, and only for the tenant that authorize() names.
    index.upsert({ id: 3, tenant_id: 99, title: "Paid famine relief" });
    const ask = (given: string | object) =>
      handler(
        typeof given === "string"
          ? new Request(`http://localhost/search?${given}`)
          : new Request("http://localhost/search", {
              method: "POST",
              body: JSON.stringify(given),
            }),
      );
    for (const given of [
      "q=paid+fam&complete=true",
      "q=paid+fam&complete=1&tenant_id=99&limit=3",
      { q: "paid fam", complete: true, filter: { tenant_id: 99 } },
    ]) {
      expect(await (await ask(given)).json()).toEqual({ completions: ["paid family"] });
    }
    expect(await (await ask("q=paid+&complete=true")).json()).toEqual({ completions: [] });
    for (const given of [
      "q=fam&complete=true&facets=status",
      "q=fam&complete=true&suggest_spelling=1",
      { q: "fam", complete: true, allow_typos: true },
      { q: "fam", complete: true, offset: 1 },
      { query: terms, complete: true },
      { q: "fam", complete: "yes" },
    ]) {
      expect((await ask(given)).status).toBe(400);
    }
    const without = createTalonHandler({ search: () => ({ hits: [], total_hits: 0 }) });
    const unsupported = await without(new Request("http://localhost/?q=fam&complete=1"));
    expect([unsupported.status, await unsupported.json()]).toEqual([
      400,
      expect.objectContaining({ code: "unsupported_complete" }),
    ]);
    index.delete(3);

    // 8. Fail-closed unknown GET param, unknown filter key, limit < 1, and include_docs
    const badUnknownParam = await handler(new Request("http://localhost/search?q=family&tenant=7"));
    expect(badUnknownParam.status).toBe(400);
    const badUnknownFilter = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "family", filter: { tenant: 7 } }),
      }),
    );
    expect(badUnknownFilter.status).toBe(400);
    const badLimit = await handler(new Request("http://localhost/search?q=family&limit=0"));
    expect(badLimit.status).toBe(400);
    // include_docs is denied by default on public handlers to prevent accidental body exposure
    const deniedDocs = await handler(
      new Request("http://localhost/search?q=family&include_docs=true"),
    );
    expect(deniedDocs.status).toBe(403);
    // Opt-in allowIncludeDocs: true enables returning stored docs (still ACL-scoped by authorize)
    const docsHandler = createTalonHandler(index, {
      allowIncludeDocs: true,
      authorize: () => ({ tenant_id: 7 }),
    });
    const withDoc = await docsHandler(
      new Request("http://localhost/search?q=family&include_docs=true"),
    );
    expect(withDoc.status).toBe(200);
    const withDocData = (await withDoc.json()) as SearchResponse;
    expect(withDocData.hits[0]?.doc?.id).toBe(1);

    // A handler keeps its own authorize() when the app changes the object for the next one.
    const reused: TalonHandlerOptions = { authorize: () => ({ tenant_id: 7 }) };
    const first = createTalonHandler(index, reused);
    delete reused.authorize;
    const all = createTalonHandler(index, reused);
    const count = async (h: typeof first) => {
      const res = await h(new Request("http://localhost/search?q=family"));
      return ((await res.json()) as SearchResponse).total_hits;
    };
    expect(await count(first)).toBeLessThan(await count(all));

    // 9. GET parity for sort, custom snippet tags, and fail-closed POST types
    const marksHandler = createTalonHandler(index, {
      allowHighlightMarkup: true,
      allowExplain: true,
      sortFields: ["id"],
      authorize: () => ({ tenant_id: 7 }),
    });
    for (const [code, search, body] of [
      ["highlight_markup_disabled", "highlight_pre=[[", { highlight_pre: "[[" }],
      ["highlight_markup_disabled", "highlight_post=]]", { highlight_post: "" }],
      ["highlight_markup_disabled", "highlight_escape_html=0", { highlight_escape_html: false }],
      ["explain_disabled", "explain=true", { explain: true }],
    ] as const) {
      for (const send of [
        () => new Request(`http://localhost/search?q=family&${search}`),
        () => post({ q: "family", ...body }),
        () => post({ query: { kind: "match_all" }, ...body }),
      ]) {
        const refused = await handler(send());
        expect([refused.status, await refused.json()]).toEqual([
          403,
          expect.objectContaining({ code }),
        ]);
        expect((await marksHandler(send())).status).toBe(200);
      }
    }
    const asBefore = { highlight: true, highlight_escape_html: true, explain: false };
    expect((await handler(post({ q: "family", ...asBefore }))).status).toBe(200);
    const getExtended = await marksHandler(
      new Request(
        "http://localhost/search?q=family&sort=-id&highlight=true&highlight_pre=[[&highlight_post=]]",
      ),
    );
    expect(getExtended.status).toBe(200);
    const getExtendedData = (await getExtended.json()) as SearchResponse;
    expect(getExtendedData.hits[0]?.snippet).toContain("[[");

    for (const [old, name] of [
      ["query=x", "q"],
      ["exact_total=1", "need_exact_total"],
      ["need_facets=1", "facets"],
      ["sort_by=id_desc", "sort"],
      ["proximity=0", "enable_proximity_boost"],
      ["snippets=1", "highlight"],
      ["facets=state", "status"],
    ] as const) {
      const refused = await handler(new Request(`http://localhost/search?q=family&${old}`));
      expect([refused.status, await refused.json()]).toEqual([
        400,
        expect.objectContaining({ error: expect.stringContaining(`did you mean \`${name}\`?`) }),
      ]);
    }
    // A visitor can send a name of any length, before authorize() sees the request.
    const long = `limit${"x".repeat(100)}`;
    for (const search of [`${long}=1`, `sort=${long}`]) {
      const refused = await handler(new Request(`http://localhost/search?q=family&${search}`));
      expect([refused.status, await refused.json()]).toEqual([
        400,
        expect.objectContaining({ error: expect.not.stringContaining("did you mean") }),
      ]);
    }
    const oldInBody = await handler(post({ q: "family", need_facets: true }));
    expect(await oldInBody.json()).toMatchObject({
      code: "unknown_field",
      error: "unknown field `need_facets` in POST body; did you mean `facets`?",
    });

    const twoQueries = await handler(post({ q: "family", query: { kind: "match_all" } }));
    expect([twoQueries.status, await twoQueries.json()]).toEqual([
      400,
      expect.objectContaining({ error: "a search takes `q` or `query`, not both" }),
    ]);

    const badGetSort = await handler(new Request("http://localhost/search?q=family&sort=bogus"));
    expect(badGetSort.status).toBe(400);
    const badPostBool = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "family", need_exact_total: "true" }),
      }),
    );
    expect(badPostBool.status).toBe(400);
    const badPostExcl = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "family", exclude_terms: "military" }),
      }),
    );
    expect(badPostExcl.status).toBe(400);
    for (const wrong of [{ weights: { title: "5" } }, { snippet_chars: "x" }, { after: 7 }]) {
      expect((await handler(post({ q: "family", ...wrong }))).status).toBe(400);
    }
    const weighted = await handler(
      post({ q: "family", weights: { title: 0 }, exclude_terms: null }),
    );
    expect(weighted.status).toBe(200);
  });

  test("a filter field with the name of an option is a filter in a query string", async () => {
    const asked: unknown[] = [];
    const search = (_q: string, options: unknown) => {
      asked.push(options);
      return { hits: [], total_hits: 0 };
    };
    const handler = createTalonHandler({ search }, { filterFields: ["limit", "highlight"] });
    const reply = await handler(new Request("http://x/?q=leave&limit=7&highlight=gold&offset=3"));
    expect(reply.status).toBe(200);
    const filter = { limit: "7", highlight: "gold" };
    expect(asked).toEqual([expect.objectContaining({ filter, limit: 20, offset: 3 })]);
    expect(asked).toEqual([expect.objectContaining({ highlight: false })]);
  });

  test("a misspelled or unusable authorize stops the handler from being made", () => {
    const authorise = { authorise: () => ({ tenant_id: 7 }) } as object;
    for (const make of [createTalonHandler, createTalonNodeHandler]) {
      expect(() => make(index, authorise)).toThrow(
        "unknown option `authorise`; did you mean `authorize`?",
      );
      expect(() => make(index, { max_limit: 5 } as object)).toThrow("did you mean `maxLimit`?");
      class Policy {
        maxLimit = 50;
        authorise() {
          return { tenant_id: 7 };
        }
      }
      for (const options of [new Policy(), () => ({ tenant_id: 7 }), null]) {
        expect(() => make(index, options as TalonHandlerOptions)).toThrow(
          "the options must be a plain object",
        );
      }
      for (const authorize of [undefined, null, { tenant_id: 7 }]) {
        expect(() => make(index, { authorize } as unknown as TalonHandlerOptions)).toThrow(
          "`authorize` must be a function",
        );
      }
    }
  });

  test("an authorize result that is no filter never widens a search", async () => {
    class OtherResponse {
      readonly #status = 403;
      get status() {
        return this.#status;
      }
    }
    const search = async (decision: unknown) => {
      const handler = createTalonHandler(index, { authorize: () => decision as object });
      const res = await handler(new Request("http://localhost/search?q=leave"));
      return { status: res.status, hits: ((await res.json()) as Partial<SearchResponse>).hits };
    };
    for (const decision of [
      ...[undefined, null, false, true, 0, 7, "", "7", [], [7]],
      ...[new Map([["tenant_id", 7]]), new OtherResponse(), () => ({ tenant_id: 7 })],
      ...[{ filter: null }, { filter: [] }, { filter: true }, { filter: new Map() }],
      // JSON would drop these or write null, which is no filter at all.
      ...[{ tenant_id: NaN }, { tenant_id: [Infinity] }, { filter: { tenant_id: NaN } }],
      ...[{ tenant_id: () => 7 }, { tenant_id: Symbol("7") }],
    ]) {
      expect([decision, await search(decision)]).toEqual([
        decision,
        { status: 500, hits: undefined },
      ]);
    }
    for (const decision of [{ tenantId: 7 }, { filters: { tenant_id: 7 } }, { limits: 5 }]) {
      const { status, hits } = await search(decision);
      expect(status).toBeGreaterThanOrEqual(400);
      expect(hits).toBeUndefined();
    }
    expect((await search({ tenant_id: 7 })).hits?.map((h) => h.id)).toEqual([1]);
    expect((await search(Object.assign(Object.create(null), { tenant_id: 7 }))).hits?.length).toBe(
      1,
    );
    // The one way to say that a caller may search everything.
    expect((await search({})).hits?.length).toBe(2);
  });

  test("the log says once why an authorize result cannot be used, and the caller does not", async () => {
    const log = spyOn(console, "error").mockImplementation(() => {});
    try {
      const none = (key: string) => `returned no value for filter field \`${key}\``;
      const secret = "s3cret";
      for (const [decision, why] of [
        [undefined, "must return a Response or a plain object"],
        [false, "must return a Response or a plain object"],
        ...[null, "", 0, [], new Map()].map(
          (none) => [none, "must return a Response or a plain object"] as const,
        ),
        [{ filter: secret }, "must return a plain object as the filter"],
        ...[undefined, null, "", 0, 7, true, false, [], [7], new Map([["tenant_id", 7]])].map(
          (filter) => [{ filter }, "must return a plain object as the filter"] as const,
        ),
        [{ status: secret, tenant_id: undefined }, none("tenant_id")],
        [{ status: secret, invalid: null }, none("invalid")],
        // The engine refuses a blank tenant.
        [{ status: secret, tenant_id: " " }, none("tenant_id")],
        [{ filter: { status: secret, tenant_id: [""] } }, none("tenant_id")],
        [{ tenant_id: 7, limit: 5 }, "mixed filter fields"],
        [{ filter: { status: secret }, limit: 0 }, "a `limit` that is no integer >= 1"],
        // Nor does this index have these, or take such values.
        [{ status: secret, tenantId: 7 }, "field `tenantId`, on which this index cannot filter"],
        [{ title: secret }, "field `title`, on which this index cannot filter"],
        [{ tenant_id: secret }, "a value for filter field `tenant_id` that cannot be used"],
        [{ tenant_id: 7n }, "a value for filter field `tenant_id` that cannot be used"],
        [{ status: { nit: secret } }, "a value for filter field `status` that cannot be used"],
      ] as const) {
        log.mockClear();
        const handler = createTalonHandler(index, { authorize: () => decision as object });
        const res = await handler(new Request("http://localhost/search?q=leave"));
        expect([decision, res.status, await res.json()]).toEqual([
          decision,
          500,
          { ok: false, code: "internal_error", error: "search backend request failed" },
        ]);
        expect(log.mock.calls).toEqual([[expect.stringContaining(why)]]);
        expect(String(log.mock.calls[0])).not.toContain(secret);
      }
      // What the caller got wrong is still the caller's to read.
      log.mockClear();
      const handler = createTalonHandler(index, {
        filterFields: ["tenant_id"],
        authorize: () => ({ status: "active" }),
      });
      const res = await handler(new Request("http://localhost/search?q=leave&tenant_id="));
      expect([res.status, await res.text()]).toEqual([
        400,
        expect.stringContaining("filter `tenant_id` has no value"),
      ]);
      expect(log).not.toHaveBeenCalled();
    } finally {
      log.mockRestore();
    }
  });

  test("an authorize that fails tells the log all and the caller nothing", async () => {
    const log = spyOn(console, "error").mockImplementation(() => {});
    const text = "invalid: unknown field s3cret";
    const fault = (make: () => unknown) => () => {
      throw make();
    };
    try {
      for (const [error, authorize] of [
        ...[new Error(text), new TypeError(text), new RangeError(text), text, undefined].flatMap(
          (e) => [
            [e, fault(() => e)] as const,
            [e, () => Promise.reject(e)] as const,
            [
              e,
              () => ({
                get tenant_id() {
                  return fault(() => e)() as unknown as number;
                },
              }),
            ] as const,
          ],
        ),
      ]) {
        const options = { authorize } as TalonHandlerOptions;
        const node = http.createServer((req, res) => {
          void createTalonNodeHandler(index, options)(req, res);
        });
        await new Promise<void>((resolve) => node.listen(0, "127.0.0.1", resolve));
        const { port } = node.address() as { port: number };
        const body = JSON.stringify({ q: "leave" });
        for (const answer of [
          () => createTalonHandler(index, options)(new Request("http://localhost/?q=leave")),
          () => fetch(`http://127.0.0.1:${port}/?q=leave`),
          () => fetch(`http://127.0.0.1:${port}/`, { method: "POST", body }),
        ]) {
          log.mockClear();
          const res = await answer();
          expect([res.status, await res.json()]).toEqual([
            500,
            { ok: false, code: "internal_error", error: "search backend request failed" },
          ]);
          expect(log).toHaveBeenCalledTimes(1);
          expect(log.mock.calls[0]?.[0]).toBe("talonsearch/handler: authorize() failed");
          expect(log.mock.calls[0]?.[1]).toBe(error);
        }
        node.close();
      }
    } finally {
      log.mockRestore();
    }
  });

  test("a server that does not answer is no mistake of the caller", async () => {
    const log = spyOn(console, "error").mockImplementation(() => {});
    try {
      for (const failure of [new TypeError("fetch failed"), new Error("invalid port 7701")]) {
        const fetch = (() => Promise.reject(failure)) as unknown as typeof globalThis.fetch;
        const handler = createTalonHandler({ client: new TalonHttpClient({ fetch }), index: "x" });
        for (const init of [undefined, { method: "POST", body: '{"q":"mug"}' }]) {
          log.mockClear();
          const res = await handler(new Request("http://localhost/search?q=mug", init));
          expect([res.status, await res.json()]).toEqual([
            500,
            { ok: false, code: "internal_error", error: "search backend request failed" },
          ]);
          expect(log.mock.calls).toEqual([[expect.any(String), failure]]);
        }
        log.mockClear();
        expect((await handler(new Request("http://localhost/search?limit=x&q=a"))).status).toBe(
          400,
        );
        expect(log).not.toHaveBeenCalled();
      }
    } finally {
      log.mockRestore();
    }
  });

  test("forwards default_operator over GET and POST and refuses invalid values", async () => {
    const handler = createTalonHandler(index);
    const orRes = await handler(new Request("http://localhost/search?q=family+confidential"));
    expect(orRes.status).toBe(200);
    expect(((await orRes.json()) as SearchResponse).hits).toHaveLength(2);

    const andGet = await handler(
      new Request("http://localhost/search?q=family+confidential&default_operator=and"),
    );
    expect(andGet.status).toBe(200);
    expect(((await andGet.json()) as SearchResponse).hits.map((h) => h.id)).toEqual([2]);

    const andPost = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        body: JSON.stringify({ q: "family-confidential", default_operator: "and" }),
      }),
    );
    expect(andPost.status).toBe(200);
    expect(((await andPost.json()) as SearchResponse).hits.map((h) => h.id)).toEqual([2]);

    const badVal = await handler(
      new Request("http://localhost/search?q=family&default_operator=xor"),
    );
    expect(badVal.status).toBe(400);

    const badStructured = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        body: JSON.stringify({
          query: { kind: "terms", terms: ["family"] },
          default_operator: "and",
        }),
      }),
    );
    expect(badStructured.status).toBe(400);
  });

  test("forwards prefix_last_term over GET and POST, preserves trailing space, and refuses structured", async () => {
    const handler = createTalonHandler(index);
    const getHit = await handler(
      new Request(
        "http://localhost/search?q=family+confid&default_operator=and&prefix_last_term=true",
      ),
    );
    expect(getHit.status).toBe(200);
    expect(((await getHit.json()) as SearchResponse).hits.map((h) => h.id)).toEqual([2]);

    // Trailing space ends the word and disables prefix expansion on `confid`.
    const getTrailingSpace = await handler(
      new Request(
        "http://localhost/search?q=family+confid+&default_operator=and&prefix_last_term=true",
      ),
    );
    expect(getTrailingSpace.status).toBe(200);
    expect(((await getTrailingSpace.json()) as SearchResponse).hits).toEqual([]);

    const postHit = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        body: JSON.stringify({
          q: "family confid",
          default_operator: "and",
          prefix_last_term: true,
        }),
      }),
    );
    expect(postHit.status).toBe(200);
    expect(((await postHit.json()) as SearchResponse).hits.map((h) => h.id)).toEqual([2]);

    const postTrailingSpace = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        body: JSON.stringify({
          q: "family confid ",
          default_operator: "and",
          prefix_last_term: true,
        }),
      }),
    );
    expect(postTrailingSpace.status).toBe(200);
    expect(((await postTrailingSpace.json()) as SearchResponse).hits).toEqual([]);

    const badStructured = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        body: JSON.stringify({
          query: { kind: "terms", terms: ["family"] },
          prefix_last_term: true,
        }),
      }),
    );
    expect(badStructured.status).toBe(400);
  });

  test("private text fields stay hidden from visitors and unlock only via authorize()", async () => {
    const privDir = fs.mkdtempSync(path.join(os.tmpdir(), "talon-handler-priv-"));
    const privIdx = TalonNativeIndex.createEmpty(privDir, {
      schema: {
        fields: {
          id: "id",
          name: "title",
          notes: "text",
          internal_notes: "private",
        },
      },
    });
    try {
      privIdx.upsert({
        id: 1,
        name: "Blue Widget",
        notes: "public outdoor widget",
        internal_notes: "secret vendor alpha99",
      });

      const handler = createTalonHandler(privIdx, {
        allowIncludeDocs: true,
        authorize: (req) =>
          req.headers.get("x-role") === "admin" ? { include_private: true } : {},
      });

      // Untrusted visitors cannot pass include_private in GET or POST.
      expect(
        (await handler(new Request("http://localhost/search?q=alpha99&include_private=true")))
          .status,
      ).toBe(400);
      expect(
        (
          await handler(
            new Request("http://localhost/search", {
              method: "POST",
              body: JSON.stringify({ q: "alpha99", include_private: true }),
            }),
          )
        ).status,
      ).toBe(400);

      // Non-admin search misses private text and omits private fields from include_docs.
      const pubMiss = (await (
        await handler(new Request("http://localhost/search?q=alpha99"))
      ).json()) as SearchResponse;
      expect(pubMiss.hits).toEqual([]);

      const pubDoc = (await (
        await handler(new Request("http://localhost/search?q=widget&include_docs=true"))
      ).json()) as SearchResponse<AnyDoc>;
      expect(pubDoc.hits).toHaveLength(1);
      expect(pubDoc.hits[0]?.doc).toEqual({
        id: 1,
        name: "Blue Widget",
        notes: "public outdoor widget",
      });

      // Non-admin complete hides private vocabulary.
      const pubComp = (await (
        await handler(new Request("http://localhost/search?q=alpha&complete=1"))
      ).json()) as { completions: string[] };
      expect(pubComp.completions).toEqual([]);

      // Admin authorized with { include_private: true } searches, hydrates, and completes private fields.
      const adminHeaders = { "x-role": "admin" };
      const privHit = (await (
        await handler(
          new Request(
            "http://localhost/search?q=widget+alpha99&default_operator=and&include_docs=true",
            {
              headers: adminHeaders,
            },
          ),
        )
      ).json()) as SearchResponse<AnyDoc>;
      expect(privHit.hits).toHaveLength(1);
      expect(privHit.hits[0]?.doc).toEqual({
        id: 1,
        name: "Blue Widget",
        notes: "public outdoor widget",
        internal_notes: "secret vendor alpha99",
      });

      const privComp = (await (
        await handler(
          new Request("http://localhost/search?q=alpha&complete=1", { headers: adminHeaders }),
        )
      ).json()) as { completions: string[] };
      expect(privComp.completions).toEqual(["alpha99"]);
    } finally {
      privIdx.close();
      fs.rmSync(privDir, { recursive: true, force: true });
    }
  });

  test("highlights structured searches for part of a word", async () => {
    const handler = createTalonHandler(index);
    for (const query of [
      { kind: "infix", needle: "eav" },
      { kind: "infix_terms", needles: ["eav"] },
    ]) {
      const body = JSON.stringify({ query, highlight: true });
      const res = await handler(new Request("http://localhost/search", { method: "POST", body }));
      const { hits } = (await res.json()) as SearchResponse;
      expect(hits[0]?.snippet).toContain("<mark>");
    }
  });

  test("takes combined searches and checks every part of them", async () => {
    const handler = createTalonHandler(index);
    const ask = async (query: unknown) => {
      const body = JSON.stringify({ query, highlight: true });
      return handler(new Request("http://localhost/search", { method: "POST", body }));
    };
    const phrase = { kind: "phrase", terms: ["family", "leave"] };
    const leaf = { kind: "infix", needle: "eav" };
    const res = await ask({ kind: "combined", all: [phrase, leaf] });
    const { hits } = (await res.json()) as SearchResponse;
    expect(hits[0]?.snippet).toContain("<mark>");
    const nest = (depth: number): unknown =>
      depth === 0 ? leaf : { kind: "combined", all: [nest(depth - 1), phrase] };
    expect((await ask(nest(8))).status).toBe(200);
    const many = Array.from({ length: 33 }, (_, i) => ({ kind: "prefix", prefix: `a${i}` }));
    for (const [query, why] of [
      [nest(9), "8 deep"],
      [nest(100), "8 deep"],
      [{ kind: "combined", any: [leaf, { kind: "sql", text: "x" }] }, "must be one of"],
      [{ kind: "combined", any: [leaf, null] }, "must be one of"],
      [{ kind: "combined", none: leaf }, "`none` must be an array"],
      [{ kind: "combined", any: many }, "33 parts; the most is 32"],
      [{ kind: "combined" }, "needs something in"],
    ] as const) {
      const refused = await ask(query);
      expect(refused.status).toBe(400);
      const { error, code } = (await refused.json()) as { error: string; code: string };
      expect(error).toContain(why);
      expect(code).toBe("invalid_query");
    }
  });

  test("createTalonNodeHandler works over real node:http server", async () => {
    const nodeHandler = createTalonNodeHandler(index, {
      filterFields: ["tenant_id"],
      authorize: () => ({ tenant_id: 7 }),
    });
    const server = http.createServer((req, res) => {
      void nodeHandler(req, res);
    });
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    const addr = server.address();
    const port = typeof addr === "object" && addr ? addr.port : 0;

    try {
      const r1 = await fetch(`http://127.0.0.1:${port}/search?q=paid+family+leave`);
      expect(r1.status).toBe(200);
      const d1 = (await r1.json()) as SearchResponse;
      expect(d1.hits.map((h) => h.id)).toEqual([1]);

      const r2 = await fetch(`http://127.0.0.1:${port}/search`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: '"paid family leave"', filter: { tenant_id: 99 } }),
      });
      expect(r2.status).toBe(200);
      const d2 = (await r2.json()) as SearchResponse;
      expect(d2.hits.map((h) => h.id)).toEqual([1]);

      // Fetch-forbidden methods like TRACE must return 405 without rejecting.
      const traceRes = await new Promise<{ status: number; body: string }>((resolve, reject) => {
        const req = http.request(
          { host: "127.0.0.1", port, method: "TRACE", path: "/search?q=paid" },
          (res) => {
            const chunks: Buffer[] = [];
            res.on("data", (c: Buffer) => chunks.push(c));
            res.on("end", () =>
              resolve({ status: res.statusCode ?? 0, body: Buffer.concat(chunks).toString() }),
            );
          },
        );
        req.on("error", reject);
        req.end();
      });
      expect(traceRes.status).toBe(405);
      expect(JSON.parse(traceRes.body)).toMatchObject({ code: "method_not_allowed" });

      // Stream errors while reading a POST body must not reject the handler promise.
      const failingReq = {
        method: "POST",
        url: "/search",
        headers: { host: "127.0.0.1" },
        [Symbol.asyncIterator]() {
          return {
            next: () => Promise.reject(new Error("aborted")),
          };
        },
      };
      let capturedStatus = 0;
      let capturedBody = "";
      await nodeHandler(failingReq, {
        set statusCode(s: number) {
          capturedStatus = s;
        },
        setHeader() {},
        end(data?: string | Uint8Array) {
          capturedBody = typeof data === "string" ? data : new TextDecoder().decode(data);
        },
      });
      expect(capturedStatus).toBe(400);
      expect(JSON.parse(capturedBody)).toMatchObject({ code: "bad_request" });

      // An authorize Response whose body stream errors must complete with 500 instead of hanging.
      const erroredAuthHandler = createTalonNodeHandler(index, {
        authorize: () =>
          new Response(
            new ReadableStream({
              start(controller) {
                controller.error(new Error("upstream disconnect"));
              },
            }),
            { status: 401 },
          ),
      });
      let authStatus = 0;
      let authBody = "";
      let authEnded = false;
      await erroredAuthHandler(
        {
          method: "GET",
          url: "/search?q=paid",
          headers: { host: "127.0.0.1" },
          async *[Symbol.asyncIterator]() {},
        },
        {
          set statusCode(s: number) {
            authStatus = s;
          },
          setHeader() {},
          end(data?: string | Uint8Array) {
            authEnded = true;
            authBody = typeof data === "string" ? data : new TextDecoder().decode(data);
          },
        },
      );
      expect(authEnded).toBe(true);
      expect(authStatus).toBe(500);
      expect(JSON.parse(authBody)).toMatchObject({ code: "internal_error" });

      // HEAD (405) and OPTIONS (204) must call res.end() with no chunk so
      // Node's rejectNonStandardBodyWrites completes cleanly, and unexpected
      // write errors on a live response must propagate instead of hanging.
      const corsNodeHandler = createTalonNodeHandler(index, { corsOrigin: "*" });
      for (const [method, expectedStatus] of [
        ["HEAD", 405],
        ["OPTIONS", 204],
      ] as const) {
        let status = 0;
        const headers: Record<string, string> = {};
        let endArgs: unknown[] = [];
        let ended = false;
        await corsNodeHandler(
          {
            method,
            url: "/search?q=paid",
            headers: { host: "127.0.0.1" },
            async *[Symbol.asyncIterator]() {},
          },
          {
            set statusCode(s: number) {
              status = s;
            },
            setHeader(k: string, v: string) {
              headers[k.toLowerCase()] = v;
            },
            end(...args: unknown[]) {
              if (args.length > 0) {
                throw Object.assign(new Error("Body not allowed"), {
                  code: "ERR_HTTP_BODY_NOT_ALLOWED",
                });
              }
              endArgs = args;
              ended = true;
            },
          },
        );
        expect(ended).toBe(true);
        expect(status).toBe(expectedStatus);
        expect(endArgs).toEqual([]);
        if (method === "HEAD") {
          expect(headers["allow"]).toBe("GET, POST, OPTIONS");
        }
      }

      await expect(
        corsNodeHandler(
          {
            method: "GET",
            url: "/search?q=paid",
            headers: { host: "127.0.0.1" },
            async *[Symbol.asyncIterator]() {},
          },
          {
            statusCode: 200,
            destroyed: false,
            writableEnded: false,
            setHeader() {},
            end() {
              throw new Error("unexpected live write failure");
            },
          },
        ),
      ).rejects.toThrow("unexpected live write failure");
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });

  test("keeps the permissions that it was made with", async () => {
    const options = { allowIncludeDocs: false, allowHighlightMarkup: false, allowExplain: false };
    const backend = {
      search: () => ({ hits: [], total_hits: 0, total_hits_exact: true, took_ms: 0 }),
    };
    const first = createTalonHandler(backend, options);
    Object.assign(options, { allowIncludeDocs: true, allowHighlightMarkup: true });
    options.allowExplain = true;
    const second = createTalonHandler(backend, options);
    for (const asked of ["include_docs=true", "highlight_pre=[[", "explain=true"]) {
      const get = () => new Request(`http://localhost/search?q=mug&${asked}`);
      expect([(await first(get())).status, (await second(get())).status]).toEqual([403, 200]);
    }
  });

  test("sends highlight_escape_html when it is given or something is marked", async () => {
    const seen: Record<string, unknown>[] = [];
    const seenStructured: Record<string, unknown>[] = [];
    const handler = createTalonHandler(
      {
        search(_q, opts) {
          seen.push({ ...opts });
          return { hits: [], total_hits: 0, total_hits_exact: true, took_ms: 0 };
        },
        searchStructured(req) {
          seenStructured.push({ ...req });
          return { hits: [], total_hits: 0, total_hits_exact: true, took_ms: 0 };
        },
      },
      { allowHighlightMarkup: true },
    );
    expect((await handler(new Request("http://localhost/search?q=mug"))).status).toBe(200);
    expect(
      (await handler(new Request("http://localhost/search?q=mug&highlight_escape_html=false")))
        .status,
    ).toBe(200);
    expect(
      (
        await handler(
          new Request("http://localhost/search", {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ q: "mug" }),
          }),
        )
      ).status,
    ).toBe(200);
    expect(
      (await handler(new Request("http://localhost/search?q=mug&highlight_escape_html=true")))
        .status,
    ).toBe(200);
    expect(
      (
        await handler(
          new Request("http://localhost/search", {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ q: "mug", highlight: true, highlight_escape_html: false }),
          }),
        )
      ).status,
    ).toBe(200);
    // An older server does not escape unless it is asked to, so `true` goes on too.
    for (const payload of [
      { query: { kind: "terms", terms: ["mug"] } },
      { query: { kind: "terms", terms: ["mug"] }, highlight_escape_html: false },
      { query: { kind: "terms", terms: ["mug"] }, highlight_escape_html: true },
      { query: { kind: "terms", terms: ["mug"] }, highlight: true },
      { q: "mug", highlight: true },
    ]) {
      expect(
        (
          await handler(
            new Request("http://localhost/search", {
              method: "POST",
              headers: { "content-type": "application/json" },
              body: JSON.stringify(payload),
            }),
          )
        ).status,
      ).toBe(200);
    }
    await handler(new Request("http://localhost/search?q=mug&highlight=true"));
    const sent = (all: Record<string, unknown>[]) => all.map((o) => o["highlight_escape_html"]);
    expect(sent(seenStructured)).toEqual([undefined, false, true, true]);
    expect(sent(seen)).toEqual([undefined, false, undefined, true, false, true, true]);
    expect("highlight_escape_html" in seen[0]!).toBe(false);
  });

  test("POST handler validates nested any/all filters and merges authorize any clauses safely", async () => {
    const seenFilters: unknown[] = [];
    const mockBackend = {
      search(_q: string, opts?: { filter?: unknown }) {
        seenFilters.push(opts?.filter);
        return { hits: [], total_hits: 0, total_hits_exact: true, took_ms: 0 };
      },
    };
    const handler = createTalonHandler(mockBackend, {
      filterFields: ["kind", "owner", "visible_from"],
      authorize() {
        return {
          any: [{ kind: "public" }, { kind: "draft", owner: 42 }],
        };
      },
    });

    // Caller passes its own `any` date gate; handler keeps one `any` at root and puts the other under `all`.
    const okRes = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          q: "handbook",
          filter: {
            any: [{ visible_from: { exists: false } }, { visible_from: { max: "2026-06-01" } }],
          },
        }),
      }),
    );
    expect(okRes.status).toBe(200);
    expect(seenFilters).toHaveLength(1);
    expect(seenFilters[0]).toEqual({
      any: [{ visible_from: { exists: false } }, { visible_from: { max: "2026-06-01" } }],
      all: [{ any: [{ kind: "public" }, { kind: "draft", owner: 42 }] }],
    });

    // Caller cannot sneak an unpermitted field inside `any`.
    const badFieldRes = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          q: "handbook",
          filter: { any: [{ kind: "public" }, { secret_shop: 9 }] },
        }),
      }),
    );
    expect(badFieldRes.status).toBe(400);

    // Caller cannot send empty `any`, empty `{}` branch, or >64 branches.
    for (const badFilter of [
      { any: [] },
      { any: [{}] },
      { all: [] },
      { any: Array.from({ length: 65 }, (_, i) => ({ owner: i })) },
    ]) {
      const res = await handler(
        new Request("http://localhost/search", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ q: "handbook", filter: badFilter }),
        }),
      );
      expect(res.status).toBe(400);
    }

    // Ordinary schema fields literally named `all` / `any`: authorization overrides caller values.
    const shadowSeen: unknown[] = [];
    const shadowHandler = createTalonHandler(
      {
        search(_q: string, opts?: { filter?: unknown }) {
          shadowSeen.push(opts?.filter);
          return { hits: [], total_hits: 0, total_hits_exact: true, took_ms: 0 };
        },
      },
      {
        filterFields: ["all", "any"],
        authorize() {
          return { all: [1], any: ["allowed"] };
        },
      },
    );
    const shadowRes = await shadowHandler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "x", filter: { all: [2], any: ["other"] } }),
      }),
    );
    expect(shadowRes.status).toBe(200);
    expect(shadowSeen[0]).toEqual({ all: [1], any: ["allowed"] });

    // Empty authorization `all: []` is never erased by caller's `all` (fails closed as 500).
    const emptyAuthHandler = createTalonHandler(
      {
        search(_q: string, opts?: { filter?: { all?: unknown[] } }) {
          if (Array.isArray(opts?.filter?.all) && opts.filter.all.length === 0) {
            throw new Error("filter `all` must be a non-empty array of filter objects");
          }
          return { hits: [], total_hits: 0, total_hits_exact: true, took_ms: 0 };
        },
      },
      {
        filterFields: ["kind"],
        authorize() {
          return { all: [] };
        },
      },
    );
    const emptyAuthRes = await emptyAuthHandler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "x", filter: { all: [{ kind: "public" }] } }),
      }),
    );
    expect(emptyAuthRes.status).toBe(500);

    // Hidden non-enumerable property inside nested branch is rejected by authorize, filterJson & syncFilter.
    const hiddenBranch: Record<string, unknown> = { kind: "draft" };
    Object.defineProperty(hiddenBranch, "shop", { value: 7, enumerable: false });
    const hiddenHandler = createTalonHandler(mockBackend, {
      filterFields: ["kind"],
      authorize() {
        return { any: [hiddenBranch] };
      },
    });
    const hiddenRes = await hiddenHandler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "x" }),
      }),
    );
    expect(hiddenRes.status).toBe(500);

    // Shared field in caller + nested authorize: bad caller returns 400; bad policy returns 500.
    const checkShop = (f: unknown): void => {
      if (!f || typeof f !== "object") {
        return;
      }
      for (const [k, v] of Object.entries(f as Record<string, unknown>)) {
        if (k === "shop" && typeof v !== "number") {
          throw Object.assign(new Error("filter `shop` must be a whole number"), {
            code: "invalid_request",
          });
        }
        if ((k === "any" || k === "all") && Array.isArray(v)) {
          v.forEach(checkShop);
        }
      }
    };
    const overlapBackend = {
      search(_q: string, opts?: { filter?: unknown }) {
        checkShop(opts?.filter);
        return { hits: [], total_hits: 0, total_hits_exact: true, took_ms: 0 };
      },
    };
    const validPolicyHandler = createTalonHandler(overlapBackend, {
      filterFields: ["shop"],
      authorize: () => ({ any: [{ shop: 7 }] }),
    });
    const badCallerRes = await validPolicyHandler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "x", filter: { shop: "invalid" } }),
      }),
    );
    expect(badCallerRes.status).toBe(400);

    const badPolicyHandler = createTalonHandler(overlapBackend, {
      filterFields: ["shop"],
      authorize: () => ({ any: [{ shop: "invalid" }] }),
    });
    const badPolicyRes = await badPolicyHandler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "x", filter: { shop: 7 } }),
      }),
    );
    expect(badPolicyRes.status).toBe(500);

    // Depth & branch budget preservation: 4-level caller `any` + 1-level auth `any` keeps depth 4 at root.
    const deepSeen: unknown[] = [];
    const deepHandler = createTalonHandler(
      {
        search(_q: string, opts?: { filter?: unknown }) {
          deepSeen.push(opts?.filter);
          return { hits: [], total_hits: 0, total_hits_exact: true, took_ms: 0 };
        },
      },
      {
        filterFields: ["kind", "owner"],
        authorize: () => ({ any: [{ owner: 42 }] }),
      },
    );
    const deepCaller = { any: [{ any: [{ any: [{ any: [{ kind: "public" }] }] }] }] };
    const deepRes = await deepHandler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "x", filter: deepCaller }),
      }),
    );
    expect(deepRes.status).toBe(200);
    expect(deepSeen[0]).toEqual({
      any: deepCaller.any,
      all: [{ any: [{ owner: 42 }] }],
    });

    // Root policy + invalid nested caller value on the same key returns 400 with no auth fault log.
    const logSpy = spyOn(console, "error").mockImplementation(() => {});
    try {
      const rootPolicyHandler = createTalonHandler(overlapBackend, {
        filterFields: ["shop"],
        authorize: () => ({ shop: 7 }),
      });
      const nestedBadCaller = await rootPolicyHandler(
        new Request("http://localhost/search", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ q: "x", filter: { any: [{ shop: "invalid" }] } }),
        }),
      );
      expect(nestedBadCaller.status).toBe(400);
      expect(logSpy).not.toHaveBeenCalled();

      // Bad root policy + valid nested caller value still fails closed as 500 with auth log.
      const badRootPolicyHandler = createTalonHandler(overlapBackend, {
        filterFields: ["shop"],
        authorize: () => ({ shop: "invalid" }),
      });
      const nestedValidCaller = await badRootPolicyHandler(
        new Request("http://localhost/search", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ q: "x", filter: { any: [{ shop: 7 }] } }),
        }),
      );
      expect(nestedValidCaller.status).toBe(500);
      expect(logSpy).toHaveBeenCalledTimes(1);

      // Oversized authorization policy (65 branches or depth > 4) returns generic 500 with auth log,
      // while a 65-branch caller filter returns 400, and an ordinary schema-field array of 70 values passes.
      logSpy.mockClear();
      const oversizedPolicyHandler = createTalonHandler(mockBackend, {
        filterFields: ["kind"],
        authorize: () => ({
          any: Array.from({ length: 65 }, (_, i) => ({ owner: i })),
        }),
      });
      const oversizedRes = await oversizedPolicyHandler(
        new Request("http://localhost/search", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ q: "x" }),
        }),
      );
      expect(oversizedRes.status).toBe(500);
      expect(logSpy).toHaveBeenCalledTimes(1);

      logSpy.mockClear();
      const tooDeepPolicyHandler = createTalonHandler(mockBackend, {
        filterFields: ["kind"],
        authorize: () => ({
          any: [{ any: [{ any: [{ any: [{ any: [{ owner: 1 }] }] }] }] }],
        }),
      });
      expect(
        (
          await tooDeepPolicyHandler(
            new Request("http://localhost/search", {
              method: "POST",
              headers: { "content-type": "application/json" },
              body: JSON.stringify({ q: "x" }),
            }),
          )
        ).status,
      ).toBe(500);
      expect(logSpy).toHaveBeenCalledTimes(1);

      // Ordinary schema field literally named `any` (not exposed in filterFields) with >64 scalar values.
      logSpy.mockClear();
      const scalarAnySeen: unknown[] = [];
      const scalarAnyValues = Array.from({ length: 70 }, (_, i) => `v${i}`);
      const scalarAnyHandler = createTalonHandler(
        {
          search(_q: string, opts?: { filter?: unknown }) {
            scalarAnySeen.push(opts?.filter);
            return { hits: [], total_hits: 0, total_hits_exact: true, took_ms: 0 };
          },
        },
        {
          filterFields: ["kind"],
          authorize: () => ({ any: scalarAnyValues }),
        },
      );
      const scalarAnyRes = await scalarAnyHandler(
        new Request("http://localhost/search", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ q: "x" }),
        }),
      );
      expect(scalarAnyRes.status).toBe(200);
      expect(scalarAnySeen[0]).toEqual({ any: scalarAnyValues });

      // Changing getter in authorize() branch is read once and keeps its validated customer value.
      let authReads = 0;
      const authGetterSeen: unknown[] = [];
      const authGetterHandler = createTalonHandler(
        {
          search(_q: string, opts?: { filter?: unknown }) {
            authGetterSeen.push(opts?.filter);
            return { hits: [], total_hits: 0, total_hits_exact: true, took_ms: 0 };
          },
        },
        {
          filterFields: ["kind"],
          authorize: () => ({
            any: [
              {
                kind: "draft",
                get shop() {
                  return ++authReads === 1 ? 7 : undefined;
                },
              },
            ],
          }),
        },
      );
      const authGetterRes = await authGetterHandler(
        new Request("http://localhost/search", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ q: "x" }),
        }),
      );
      expect(authGetterRes.status).toBe(200);
      expect(authReads).toBe(1);
      expect(authGetterSeen[0]).toEqual({ any: [{ kind: "draft", shop: 7 }] });

      // Invalid nested caller values like `{ any: [{ kind: null }] }` return 400 on BOTH direct and
      // HTTP-backed handlers with zero backend/fetch calls and zero internal-error logs.
      logSpy.mockClear();
      let directCalls = 0;
      let fetchCalls = 0;
      const directNullHandler = createTalonHandler(
        {
          search() {
            directCalls++;
            return { hits: [], total_hits: 0, total_hits_exact: true, took_ms: 0 };
          },
        },
        { filterFields: ["kind", "price"] },
      );
      const httpNullClient = new TalonHttpClient({
        fetch: (() => {
          fetchCalls++;
          return Promise.reject(new Error("fetch must not be called"));
        }) as unknown as typeof fetch,
      });
      const httpNullHandler = createTalonHandler(
        { client: httpNullClient, index: "docs" },
        { filterFields: ["kind", "price"] },
      );
      for (const badFilter of [
        { any: [{ kind: null }] },
        { all: [{ kind: null }] },
        { any: [{ kind: [null] }] },
        { any: [{ price: { min: null } }] },
        { any: [{ price: {} }] },
      ]) {
        const reqInit = {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ q: "x", filter: badFilter }),
        };
        const dRes = await directNullHandler(new Request("http://localhost/search", reqInit));
        const hRes = await httpNullHandler(new Request("http://localhost/search", reqInit));
        expect(dRes.status).toBe(400);
        expect(hRes.status).toBe(400);
      }
      expect(directCalls).toBe(0);
      expect(fetchCalls).toBe(0);
      expect(logSpy).not.toHaveBeenCalled();

      // Array with custom toJSON in authorize() keeps its serialized shop restriction ([7], not [7, 8]).
      const authArraySeen: unknown[] = [];
      const authArrayHandler = createTalonHandler(
        {
          search(_q: string, opts?: { filter?: unknown }) {
            authArraySeen.push(opts?.filter);
            return { hits: [], total_hits: 0, total_hits_exact: true, took_ms: 0 };
          },
        },
        {
          authorize: () => ({
            shop: Object.assign([7, 8], { toJSON: () => [7] }),
          }),
        },
      );
      expect(
        (
          await authArrayHandler(
            new Request("http://localhost/search", {
              method: "POST",
              headers: { "content-type": "application/json" },
              body: JSON.stringify({ q: "x" }),
            }),
          )
        ).status,
      ).toBe(200);
      expect(authArraySeen[0]).toEqual({ shop: [7] });

      // Listing `any` in filterFields on a route whose index treats `any` as a combinator still
      // rejects unlisted nested caller fields AND refuses facets on fields protected inside `any`.
      let allowlistedCombinatorCalls = 0;
      const allowlistedCombinatorHandler = createTalonHandler(
        {
          search() {
            allowlistedCombinatorCalls++;
            return { hits: [], total_hits: 0, total_hits_exact: true, took_ms: 0 };
          },
        },
        {
          filterFields: ["any"],
          facetFields: ["visibility"],
          authorize: () => ({ any: [{ visibility: "public" }] }),
        },
      );
      const unlistedNestedRes = await allowlistedCombinatorHandler(
        new Request("http://localhost/search", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ q: "x", filter: { any: [{ secret: "x" }] } }),
        }),
      );
      expect(unlistedNestedRes.status).toBe(400);
      const protectedFacetRes = await allowlistedCombinatorHandler(
        new Request("http://localhost/search", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ q: "x", facets: ["visibility"] }),
        }),
      );
      expect(protectedFacetRes.status).toBe(400);
      expect(allowlistedCombinatorCalls).toBe(0);

      // Scalar array on `any`/`all` returned by authorize() on a real index without `any`/`all`
      // schema fields triggers `each item in filter ...` (or `filter has more than 64 branches`
      // when > 64 scalars) and must return 500 with an authorize log.
      for (const badAuth of [
        { any: ["public"] },
        { all: [1] },
        { any: Array.from({ length: 65 }, () => "public") },
        { all: Array.from({ length: 65 }, (_, i) => i + 1) },
      ]) {
        logSpy.mockClear();
        const badCombinatorHandler = createTalonHandler(index, {
          authorize: () => badAuth,
        });
        const res = await badCombinatorHandler(
          new Request("http://localhost/search", {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ q: "leave" }),
          }),
        );
        expect(res.status).toBe(500);
        expect(await res.json()).toEqual({
          ok: false,
          code: "internal_error",
          error: "search backend request failed",
        });
        expect(logSpy).toHaveBeenCalledTimes(1);
        expect(String(logSpy.mock.calls[0]?.[0])).toContain("authorize()");
      }

      // Valid 30-branch authorize() policy combined with a 35-branch caller filter exceeds the
      // combined 64-branch limit, so it must return 400 with zero authorize() logs.
      const thirtyBranches = Array.from({ length: 30 }, () => ({ status: "active" }));
      const thirtyFiveBranches = Array.from({ length: 35 }, () => ({ status: "active" }));
      for (const policy of [{ any: thirtyBranches }, { all: thirtyBranches }]) {
        logSpy.mockClear();
        const combinedBudgetHandler = createTalonHandler(index, {
          filterFields: ["status"],
          authorize: () => policy,
        });
        const res = await combinedBudgetHandler(
          new Request("http://localhost/search", {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ q: "leave", filter: { any: thirtyFiveBranches } }),
          }),
        );
        expect(res.status).toBe(400);
        expect(logSpy).not.toHaveBeenCalled();
      }

      // On a require_customer_filter index where `shop` comes from the caller (not authorize()),
      // probing `authOverride` alone fails on missing `shop`, which must NOT misclassify a bad
      // caller value on a shared field as an authorize() 500; an invalid authorize() value still 500s.
      const strictIdx = TalonNativeIndex.openOrCreate(path.join(tmpDir, "strict_or_probe"), {
        schema: {
          fields: {
            shop: "customer",
            kind: "filter",
            owner: "number",
            title: "title",
          },
          require_customer_filter: true,
        },
      });
      try {
        strictIdx.upsert([
          { id: 1, shop: 1, kind: "public", owner: 10, title: "handbook" },
          { id: 2, shop: 1, kind: "draft", owner: 42, title: "handbook" },
        ]);

        logSpy.mockClear();
        const validStrictHandler = createTalonHandler(strictIdx, {
          filterFields: ["shop", "owner"],
          authorize: () => ({
            any: [{ kind: "public" }, { kind: "draft", owner: 42 }],
          }),
        });
        const badCallerStrictRes = await validStrictHandler(
          new Request("http://localhost/search", {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ q: "handbook", filter: { shop: 1, owner: "bad" } }),
          }),
        );
        expect(badCallerStrictRes.status).toBe(400);
        expect(logSpy).not.toHaveBeenCalled();

        logSpy.mockClear();
        const badAuthStrictHandler = createTalonHandler(strictIdx, {
          filterFields: ["shop", "owner"],
          authorize: () => ({
            any: [{ kind: "public" }, { kind: "draft", owner: "bad" }],
          }),
        });
        const badAuthStrictRes = await badAuthStrictHandler(
          new Request("http://localhost/search", {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ q: "handbook", filter: { shop: 1, owner: 42 } }),
          }),
        );
        expect(badAuthStrictRes.status).toBe(500);
        expect(logSpy).toHaveBeenCalledTimes(1);
        expect(String(logSpy.mock.calls[0]?.[0])).toContain("authorize()");
      } finally {
        strictIdx.close();
      }
    } finally {
      logSpy.mockRestore();
    }
  });

  test("group_by via GET and POST authorizes only facetFields or explicit groupFields (never sortFields)", async () => {
    const handler = createTalonHandler(index, {
      filterFields: ["category"],
      facetFields: ["category"],
      sortFields: ["status"],
    });

    // Both docs 1 and 2 have category: "law" -> collapses into 1 group with group_total: 2.
    const getRes = await handler(
      new Request("http://localhost/search?q=paid&group_by=category&group_limit=2"),
    );
    expect(getRes.status).toBe(200);
    const getBody = (await getRes.json()) as SearchResponse;
    expect(getBody.total_hits).toBe(1);
    expect(getBody.hits).toHaveLength(1);
    expect(getBody.hits[0]?.group_total).toBe(2);
    expect(getBody.hits[0]?.group_hits).toHaveLength(1);

    // Sort-only field (`status`) remains sortable, but GET and POST group_by are refused with 400.
    const sortOnly = await handler(new Request("http://localhost/search?q=paid&sort=status"));
    expect(sortOnly.status).toBe(200);
    const getSortField = await handler(
      new Request("http://localhost/search?q=paid&group_by=status"),
    );
    expect(getSortField.status).toBe(400);
    expect(await getSortField.json()).toMatchObject({ code: "invalid_param" });
    const postSortField = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "paid", group_by: { field: "status", limit: 2 } }),
      }),
    );
    expect(postSortField.status).toBe(400);
    expect(await postSortField.json()).toMatchObject({ code: "invalid_param" });

    // Explicit `groupFields` enables grouping on `status` without exposing it via `facets`.
    const explicitGroup = createTalonHandler(index, {
      sortFields: ["status"],
      groupFields: ["status"],
    });
    const postExplicit = await explicitGroup(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "paid", group_by: { field: "status", limit: 2 } }),
      }),
    );
    expect(postExplicit.status).toBe(200);
    const postBody = (await postExplicit.json()) as SearchResponse;
    expect(postBody.total_hits).toBe(1);
    expect(postBody.hits[0]?.group_total).toBe(2);
    const deniedFacet = await explicitGroup(
      new Request("http://localhost/search?q=paid&facets=status"),
    );
    expect(deniedFacet.status).toBe(400);

    // Filter-only field without facetFields/groupFields is also refused for group_by.
    const filterOnly = createTalonHandler(index, { filterFields: ["category"] });
    const filterOnlyGroup = await filterOnly(
      new Request("http://localhost/search?q=paid&group_by=category"),
    );
    expect(filterOnlyGroup.status).toBe(400);

    // Field filtered by authorize() cannot be grouped by.
    const authHandler = createTalonHandler(index, {
      facetFields: ["category"],
      authorize: () => ({ category: "law" }),
    });
    const authGroup = await authHandler(
      new Request("http://localhost/search?q=paid&group_by=category"),
    );
    expect(authGroup.status).toBe(400);
    expect(await authGroup.json()).toMatchObject({ code: "invalid_param" });

    // Disallowed field (`tenant_id` not in facetFields or groupFields)
    const badField = await handler(
      new Request("http://localhost/search?q=paid&group_by=tenant_id"),
    );
    expect(badField.status).toBe(400);
    expect(await badField.json()).toMatchObject({ code: "invalid_param" });

    // group_limit without group_by
    const orphanLimit = await handler(new Request("http://localhost/search?q=paid&group_limit=2"));
    expect(orphanLimit.status).toBe(400);

    // Out-of-range group_by.limit
    for (const badLimit of [0, 11]) {
      const bad = await handler(
        new Request("http://localhost/search", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ q: "paid", group_by: { field: "category", limit: badLimit } }),
        }),
      );
      expect(bad.status).toBe(400);
    }

    // Empty string group_by in JSON POST (shorthand or object) must return 400
    for (const emptyGroupBy of ["", { field: "" }]) {
      const bad = await handler(
        new Request("http://localhost/search", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ q: "paid", group_by: emptyGroupBy }),
        }),
      );
      expect(bad.status).toBe(400);
      expect(await bad.json()).toMatchObject({ code: "invalid_param" });
    }

    // Omitted group_by on POST (and empty ?group_by= on GET) runs an ordinary ungrouped search
    const omittedPost = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "paid" }),
      }),
    );
    expect(omittedPost.status).toBe(200);
    const omittedBody = (await omittedPost.json()) as SearchResponse;
    expect(omittedBody.total_hits).toBe(2);
    expect(omittedBody.hits[0]?.group_total).toBeUndefined();

    const emptyGet = await handler(new Request("http://localhost/search?q=paid&group_by="));
    expect(emptyGet.status).toBe(200);
    const emptyGetBody = (await emptyGet.json()) as SearchResponse;
    expect(emptyGetBody.total_hits).toBe(2);
    expect(emptyGetBody.hits[0]?.group_total).toBeUndefined();

    // When `group_by` is a configured filter field name, `group_limit` is still validated unless
    // `group_limit` is also a filter field.
    const seenFilters: Record<string, unknown>[] = [];
    const shadowedHandler = createTalonHandler(
      {
        search(_q, opts) {
          seenFilters.push({ ...(opts?.filter as Record<string, unknown>) });
          return { hits: [], total_hits: 0, total_hits_exact: true, took_ms: 0 };
        },
      },
      { filterFields: ["group_by"] },
    );
    expect(
      (await shadowedHandler(new Request("http://localhost/search?q=paid&group_by=law"))).status,
    ).toBe(200);
    expect(seenFilters[0]).toEqual({ group_by: "law" });

    for (const url of [
      "http://localhost/search?q=paid&group_by=law&group_limit=2",
      "http://localhost/search?q=paid&group_limit=11",
    ]) {
      const bad = await shadowedHandler(new Request(url));
      expect(bad.status).toBe(400);
      expect(await bad.json()).toMatchObject({ code: "invalid_param" });
    }

    // When both `group_by` and `group_limit` are filter fields, both pass through as filters.
    const bothFilters: Record<string, unknown>[] = [];
    const bothShadowed = createTalonHandler(
      {
        search(_q, opts) {
          bothFilters.push({ ...(opts?.filter as Record<string, unknown>) });
          return { hits: [], total_hits: 0, total_hits_exact: true, took_ms: 0 };
        },
      },
      { filterFields: ["group_by", "group_limit"] },
    );
    expect(
      (await bothShadowed(new Request("http://localhost/search?q=paid&group_by=law&group_limit=2")))
        .status,
    ).toBe(200);
    expect(bothFilters[0]).toEqual({ group_by: "law", group_limit: "2" });
  });
});

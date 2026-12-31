import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createTalonHandler } from "../src/handler.ts";
import { TalonHttpClient } from "../src/http.ts";
import {
  TalonNativeIndex as BunNativeIndex,
  type WriterHealth as BunWriterHealth,
  type WriterHealthState as BunWriterHealthState,
} from "../src/native-bun.ts";
import { TalonNativeIndex, type WriterHealth, type WriterHealthState } from "../src/native.ts";
import type { AnyDoc, FieldList } from "../src/types.ts";
import { addressOf } from "./address.ts";

const REPO_ROOT = path.resolve(import.meta.dir, "../../..");
const DAEMON_BIN = path.join(REPO_ROOT, "target/release/talonsearchd");

let tmpDir = "";
let daemon: ChildProcess | null = null;
let httpPort = 0;
let httpUnix = "";

async function startDaemon(): Promise<void> {
  tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_ts_test_"));
  httpUnix = path.join(tmpDir, "http.sock");
  const dataDir = path.join(tmpDir, "data");

  daemon = spawn(
    DAEMON_BIN,
    ["--data-dir", dataDir, "--http", "127.0.0.1:0", "--http-unix", httpUnix, "--slow-ms=0"],
    { stdio: ["ignore", "ignore", "pipe"] },
  );
  httpPort = Number((await addressOf(daemon)).split(":")[1]);
}

describe("talonsearch client transports + hybrid state.shm sync", () => {
  beforeAll(async () => {
    await startDaemon();
  });

  afterAll(() => {
    daemon?.kill("SIGTERM");
    daemon = null;
    if (tmpDir) {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  test("HTTP TCP, HTTP Unix socket, and zero-JSON hybrid read_only_live native sync", async () => {
    const http = new TalonHttpClient({ baseUrl: `http://127.0.0.1:${httpPort}` });
    const httpUds = new TalonHttpClient({ baseUrl: "http://localhost", unix: httpUnix });

    const health = await http.health();
    expect(health.ok).toBe(true);
    expect(typeof health.git_sha).toBe("string");
    expect(TalonNativeIndex.version()).toBe(`${health.version}+${health.git_sha}`);
    const buildInfo = TalonNativeIndex.buildInfo();
    expect(buildInfo.version).toBe(health.version);
    expect(buildInfo.git_sha).toBe(health.git_sha ?? "");
    expect(buildInfo.build_version).toBe(`${health.version}+${health.git_sha}`);

    await http.createIndex("articles", {
      schema: {
        fields: {
          tenant_id: "customer",
          category: "filter",
          status: "filter",
          year: "number",
          code: "code",
          title: "title",
          body: "text",
        },
        language: "english",
        synonyms: [["writeup", "disciplinary"]],
      },
    });

    // Hybrid zero-IPC native reader auto-resolves libtalonsearch_ffi and syncs via state.shm!
    const indexDir = path.join(tmpDir, "data/articles");
    const liveReader = TalonNativeIndex.openReadOnlyLive<AnyDoc>(indexDir);

    try {
      // 1. Batch upsert via HTTP TCP
      const up = await http.upsert("articles", [
        {
          id: 1,
          tenant_id: 7,
          category: "law",
          status: "active",
          year: 2025,
          code: "LAW-001",
          title: "Paid Family Leave",
          body: "State paid family leave insurance benefit program.",
        },
        {
          id: 2,
          tenant_id: 7,
          category: "form",
          status: "active",
          year: 2025,
          code: "MCQUEEN-02",
          title: "Disciplinary Warning Form",
          body: "Formal coaching and disciplinary documentation.",
        },
      ]);
      expect(up).toBe(2);

      // 2. Hybrid native reader sees live HTTP writes immediately via zero-JSON talon_search_filtered!
      const nativeHit = liveReader.search("family | leave", {
        filter: { tenant_id: 7, status: "active", year: { min: 2024 } },
        need_exact_total: true,
      });
      expect(nativeHit.hits.length).toBe(1);
      expect(nativeHit.hits[0]?.id).toBe(1);
      expect(nativeHit.total_hits).toBe(1);

      // 3. Synonym match over HTTP Unix Domain Socket
      const udsHit = await httpUds.search("articles", "writeup");
      expect(udsHit.hits.length).toBe(1);
      expect(udsHit.hits[0]?.id).toBe(2);

      // 4. Infix match via zero-JSON native reader
      const infixHit = liveReader.search("@(title,code) *ueen*");
      expect(infixHit.hits.length).toBe(1);
      expect(infixHit.hits[0]?.id).toBe(2);

      // A search that asks for too much is refused on every route, and the next one works.
      const phrase = `"${"family ".repeat(257)}"`;
      const refused = "257 words in one phrase; the most is 256";
      expect(() => liveReader.search(phrase)).toThrow(refused);
      expect(() => liveReader.search(phrase, { facets: ["status"] })).toThrow(refused);
      const terms = Array.from({ length: 257 }, () => "family");
      const structured = { query: { kind: "phrase" as const, terms } };
      expect(() => liveReader.searchStructured(structured)).toThrow(refused);
      await expect(http.search("articles", phrase)).rejects.toThrow(refused);
      const get = await fetch(
        `http://127.0.0.1:${httpPort}/indexes/articles/search?q=${encodeURIComponent(phrase)}`,
      );
      expect([get.status, await get.text()]).toEqual([400, expect.stringContaining(refused)]);
      const many = await fetch(`http://127.0.0.1:${httpPort}/indexes/articles/msearch`, {
        method: "POST",
        body: JSON.stringify([{ q: "family" }, structured]),
      });
      expect([many.status, await many.text()]).toEqual([400, expect.stringContaining(refused)]);
      for (const res of [
        liveReader.search("family", { profile: true }),
        await http.search("articles", "family", { profile: true }),
      ]) {
        expect(res.hits[0]?.id).toBe(1);
        expect(res.profile?.memory_docs).toBe(2);
        expect(res.profile?.total_ms).toBeGreaterThan(0);
      }
      // `profile` in a query string is a filter where the index has a field of that name.
      const fields = { sku: "text_id", name: "title", profile: "customer" } as const;
      await http.createIndex("own", { schema: { fields } });
      await http.upsert("own", [
        { sku: "a", name: "Mug", profile: 1 },
        { sku: "b", name: "Mug", profile: 2 },
      ]);
      const mine = await fetch(`http://127.0.0.1:${httpPort}/indexes/own/search?q=mug&profile=1`);
      expect(await mine.json()).toMatchObject({ hits: [{ id: "a" }], total_hits: 1 });
      const seen = await http.search("own", "mug", { profile: true });
      expect([seen.total_hits, seen.profile?.memory_docs]).toEqual([2, 2]);
      await http.deleteIndex("own");
      for (const fields of [{ id: "text_id" }, { title: "title", url: "keep" }] as FieldList[]) {
        await http.createIndex("own", { schema: { fields } });
        const res = await fetch(`http://127.0.0.1:${httpPort}/indexes/own/search?q=mug&profile=1`);
        expect([res.status, await res.json()]).toMatchObject([
          200,
          { profile: { memory_docs: 0 } },
        ]);
        await http.deleteIndex("own");
      }

      // What the server reports about its searches, without what was searched for.
      const base = `http://127.0.0.1:${httpPort}`;
      const metrics = await fetch(`${base}/metrics`);
      expect(metrics.headers.get("content-type")).toBe("text/plain; version=0.0.4; charset=utf-8");
      const text = await metrics.text();
      const value = (row: string) =>
        Number(
          text
            .split("\n")
            .find((l) => l.startsWith(`${row} `))
            ?.slice(row.length),
        );
      const kind = `{index="articles",kind="terms"`;
      expect(value(`talonsearch_search_seconds_count${kind}}`)).toBeGreaterThan(0);
      expect(value(`talonsearch_search_seconds_bucket${kind},le="+Inf"}`)).toBe(
        value(`talonsearch_search_seconds_count${kind}}`),
      );
      expect(value(`talonsearch_documents{index="articles"}`)).toBe(2);
      expect(value(`talonsearch_memory_documents{index="articles"}`)).toBe(2);
      expect(value(`talonsearch_background_failures_total{index="articles",job="merge"}`)).toBe(0);
      expect(value("talonsearch_refused_searches_total")).toBeGreaterThanOrEqual(3);
      // Every line is a comment or `name{labels} number`.
      const odd = text
        .trimEnd()
        .split("\n")
        .filter((l) => !/^(# (HELP|TYPE) \S+ .+|[a-z_]+(\{[^{}]+\})? [\d.e+-]+)$/.test(l));
      expect(odd).toEqual([]);
      const slowRes = await fetch(`${base}/slow`);
      expect(slowRes.headers.get("content-type")).toBe("application/json");
      const slow = (await slowRes.json()) as { slow_ms: number; searches: { index: string }[] };
      expect(slow.slow_ms).toBe(0);
      expect(slow.searches.some((s) => s.index === "articles")).toBe(true);
      expect(JSON.stringify(slow)).not.toContain("family");
      expect((await fetch(`${base}/metrics`, { method: "POST" })).status).toBe(405);

      const app = createTalonHandler(liveReader);
      expect((await app(new Request("http://app/search?q=family&profile=1"))).status).toBe(400);
      for (const query of ["", "&highlight=1"]) {
        const res = await app(
          new Request(`http://app/search?q=${encodeURIComponent(phrase)}${query}`),
        );
        expect([res.status, await res.json()]).toEqual([
          400,
          { ok: false, code: "invalid_query", error: expect.stringContaining(refused) },
        ]);
      }
      expect(liveReader.search("nothingmatchesthis").hits).toEqual([]);

      // 5. Compact via HTTP -> live native reader atomically swaps to seg_2 via state.shm!
      await http.index("articles").persist();
      expect(() => liveReader.persist()).toThrow("read_only_live");
      const comp = await http.compact("articles");
      expect(comp.meta.doc_count).toBe(2);
      const afterCompact = liveReader.search('"paid family leave"');
      expect(afterCompact.hits[0]?.id).toBe(1);

      // 6. Delete via HTTP -> live native reader immediately stops returning doc 2!
      await http.delete("articles", 2);
      expect(liveReader.search("disciplinary").hits.length).toBe(0);

      // 7. Introspection (/stats), GET /documents/:id, /msearch, /flush, snippets, pretty JSON, 400/409!
      const stats = await http.stats("articles");
      expect(stats.ok).toBe(true);
      expect(stats.name).toBe("articles");
      expect(stats.documents).toBe(1);
      expect(stats.meta.doc_count).toBe(1);
      expect(stats.segment_count).toBe(1);

      const nStats = liveReader.stats();
      expect(nStats.meta.doc_count).toBe(1);
      expect(nStats.documents).toBe(1);
      expect(nStats.l0_docs).toBe(0);
      expect(nStats.segment_count).toBe(1);

      const doc1Http = await http.getDoc<AnyDoc>("articles", 1);
      expect(doc1Http?.["code"]).toBe("LAW-001");
      expect(await http.getDoc("articles", 999999)).toBeNull();
      expect(liveReader.getDoc(1)?.["code"]).toBe("LAW-001");
      expect(liveReader.getDoc(999999)).toBeNull();

      // Pretty-printed single JSON document with explicit null optional fields
      const prettyRes = await fetch(`http://127.0.0.1:${httpPort}/indexes/articles/documents`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(
          {
            id: 3,
            tenant_id: null,
            category: null,
            status: "active",
            year: null,
            code: null,
            title: "Pretty Printed Doc",
            body: "Null optional fields deserialize cleanly.",
          },
          null,
          2,
        ),
      });
      expect(prettyRes.status).toBe(200);
      await http.flush("articles");
      expect(liveReader.getDoc(3)?.title).toBe("Pretty Printed Doc");

      // Multi-search batch (/msearch) and term highlight snippets
      const ms = await http.msearch("articles", [
        { q: "family", highlight: true },
        { q: "pretty", limit: 5 },
      ]);
      expect(ms.results.length).toBe(2);
      expect(ms.results[0]?.hits[0]?.snippet).toContain("<mark>family</mark>");
      expect(ms.results[0]?.hits[0]?.highlighted_title).toMatch(/<mark>family<\/mark>/i);
      expect(ms.results[1]?.hits[0]?.id).toBe(3);

      const getRes = await fetch(
        `http://127.0.0.1:${httpPort}/indexes/articles/search?q=family&highlight=true`,
      );
      expect(getRes.status).toBe(200);
      const getJson = (await getRes.json()) as { hits: { id: number; snippet?: string }[] };
      expect(getJson.hits[0]?.id).toBe(1);
      expect(getJson.hits[0]?.snippet).toContain("<mark>family</mark>");

      // The statistics count what is in memory too.
      await http.upsert("articles", { id: 4, title: "In Memory", body: "Not in a segment yet." });
      expect(await http.stats("articles")).toMatchObject({ documents: 3, l0_docs: 1 });
      await http.delete("articles", 4);
      expect((await http.stats("articles")).documents).toBe(2);

      // An option has one name, and a slip is answered with it.
      const post = async (body: object) => {
        const url = `http://127.0.0.1:${httpPort}/indexes/articles/search`;
        const r = await fetch(url, { method: "POST", body: JSON.stringify(body) });
        type Answer = { facets?: object; hits: { snippet?: string }[]; error?: string };
        return [r.status, (await r.json()) as Answer] as const;
      };
      const long = { need_exact_total: true, facets: ["status"], enable_proximity_boost: false };
      const [status, found] = await post({ q: "family", ...long, highlight: true });
      expect(status).toBe(200);
      expect(found.facets).toBeDefined();
      for (const [other, name] of [
        ["exact_total", "need_exact_total"],
        ["need_facets", "facets"],
        ["sort_by", "sort"],
        ["field_weights", "weights"],
        ["proximity", "enable_proximity_boost"],
        ["snippets", "highlight"],
      ] as const) {
        const [status, { error }] = await post({ q: "family", [other]: true });
        expect([status, error]).toEqual([
          400,
          `invalid search JSON: unknown field \`${other}\`; did you mean \`${name}\`?`,
        ]);
      }
      expect(found.hits[0]?.snippet).toContain("<mark>");
      const similar_words = [{ word: "famliy", similar: ["family"] }];
      const typo = { q: "famliy", allow_typos: true };
      const near = await http.search("articles", "famliy", { allow_typos: true });
      const right = await http.search("articles", "family");
      expect(near).toMatchObject({ similar_words, total_hits: right.total_hits });
      expect(near.hits.map((h) => h.id)).toEqual(right.hits.map((h) => h.id));
      expect(await http.msearch("articles", [typo, { q: "famliy" }])).toMatchObject({
        results: [near, { total_hits: 0 }],
      });
      const asTerms = {
        query: { kind: "terms" as const, terms: ["famliy"] },
        allow_typos: true,
      };
      expect(await http.searchStructured("articles", asTerms)).toEqual(near);
      const byGet = `http://127.0.0.1:${httpPort}/indexes/articles/search?q=famliy&allow_typos=1`;
      expect(await (await fetch(byGet)).json()).toEqual(near);
      expect(liveReader.search("famliy", { allow_typos: true }).similar_words).toEqual(
        similar_words,
      );
      expect(liveReader.searchStructured(asTerms).similar_words).toEqual(similar_words);
      expect(liveReader.msearch([typo]).results[0]?.similar_words).toEqual(similar_words);
      expect(liveReader.search("family", { allow_typos: true })).not.toHaveProperty(
        "similar_words",
      );
      const meant = { hits: [], total_hits: 0, did_you_mean: "family" };
      const ask = { suggest_spelling: true };
      const termsAsked = { query: asTerms.query, ...ask };
      expect(await http.search("articles", "famliy", ask)).toEqual(meant);
      expect(await http.searchStructured("articles", termsAsked)).toEqual(meant);
      expect(await http.msearch("articles", [{ q: "famliy", ...ask }, typo])).toEqual({
        results: [meant, near],
      });
      const getMeant = byGet.replace("allow_typos=1", "suggest_spelling=1");
      expect(await (await fetch(getMeant)).json()).toEqual(meant);
      expect(liveReader.search("famliy", ask)).toEqual(meant);
      expect(liveReader.searchStructured(termsAsked)).toEqual(meant);
      expect(liveReader.msearch([{ q: "famliy", ...ask }]).results).toEqual([meant]);
      expect(liveReader.search("family", ask)).not.toHaveProperty("did_you_mean");
      expect(liveReader.search("famliy", { ...ask, allow_typos: true })).toMatchObject({
        similar_words,
        did_you_mean: "family",
      });
      const refusal = async (body: object) => (await post(body))[1].error;
      expect(await refusal({ q: "family", query: asTerms.query })).toContain("not both");
      const typed = { query: { kind: "fuzzy" as const, term: "famliy", highlight: true } };
      for (const found of [
        await http.search("articles", "famliy~1", { highlight: true }),
        await http.searchStructured("articles", typed),
        liveReader.searchStructured(typed),
      ]) {
        expect(found.hits[0]?.snippet).toMatch(/<mark>family<\/mark>/i);
      }
      const explain = { explain: true };
      const no_hits = {
        reason: "no document has `hiking` in title, code, body",
        documents: 2,
        words: [{ word: "hiking", documents: 0 }],
        fields: ["title", "code", "body"],
      };
      expect(await http.search("articles", "hiking", explain)).toMatchObject({ no_hits });
      expect(liveReader.search("hiking", explain)).toMatchObject({ no_hits });
      expect(await http.search("articles", "family", explain)).not.toHaveProperty("no_hits");
      const strict = { strict_syntax: true };
      const slipped = "invalid search: `titel` at character 2: ";
      expect(await refusal({ q: "@titel family", ...strict })).toStartWith(slipped);
      expect(
        (await fetch(`${base}/indexes/articles/search?q=family+AND&strict_syntax=1`)).status,
      ).toBe(400);
      const noText = { ...asTerms, ...strict };
      const only = "`strict_syntax` is for a search as text";
      await expect(http.searchStructured("articles", noText)).rejects.toThrow(only);
      await expect(http.msearch("articles", [noText])).rejects.toThrow(only);
      expect(() => liveReader.searchStructured(noText)).toThrow(only);
      expect(() => liveReader.search("@titel family", strict)).toThrow(slipped);
      expect(liveReader.search("@title family", strict).hits[0]?.id).toBe(1);
      expect(await http.search("articles", "@titel family")).toHaveProperty("hits.0.id", 1);

      // `default_operator: "and"` requires all space- and punctuation-split words.
      expect(liveReader.search("family missingword").hits).toHaveLength(1);
      expect(
        liveReader.search("family missingword", { default_operator: "and" }).hits,
      ).toHaveLength(0);
      expect(
        (await http.search("articles", "family missingword", { default_operator: "and" })).hits,
      ).toHaveLength(0);
      expect(
        (await http.search("articles", "paid-family", { default_operator: "and" })).hits[0]?.id,
      ).toBe(1);
      expect(
        (
          (await (
            await fetch(`${base}/indexes/articles/search?q=family+missingword&default_operator=and`)
          ).json()) as { hits: unknown[] }
        ).hits,
      ).toHaveLength(0);
      expect(
        (await fetch(`${base}/indexes/articles/search?q=family&default_operator=xor`)).status,
      ).toBe(400);
      const badOp = { ...asTerms, default_operator: "and" } as never;
      const opOnly = "`default_operator` is for a search as text";
      await expect(http.searchStructured("articles", badOp)).rejects.toThrow(opOnly);
      expect(() => liveReader.searchStructured(badOp)).toThrow(opOnly);

      // `prefix_last_term: true` prefix-matches the trailing plain word unless followed by space.
      expect(liveReader.search("paid fam").hits).toHaveLength(1);
      expect(liveReader.search("paid fam", { default_operator: "and" }).hits).toHaveLength(0);
      expect(
        liveReader.search("paid fam", { default_operator: "and", prefix_last_term: true }).hits[0]
          ?.id,
      ).toBe(1);
      expect(
        liveReader.search("paid fam ", { default_operator: "and", prefix_last_term: true }).hits,
      ).toHaveLength(0);
      expect(
        (
          await http.search("articles", "paid fam", {
            default_operator: "and",
            prefix_last_term: true,
          })
        ).hits[0]?.id,
      ).toBe(1);
      expect(
        (
          (await (
            await fetch(
              `${base}/indexes/articles/search?q=paid+fam&default_operator=and&prefix_last_term=true`,
            )
          ).json()) as { hits: Array<{ id: number }> }
        ).hits[0]?.id,
      ).toBe(1);
      const badPrefix = { ...asTerms, prefix_last_term: true } as never;
      const prefixOnly = "`prefix_last_term` is for a search as text";
      await expect(http.searchStructured("articles", badPrefix)).rejects.toThrow(prefixOnly);
      expect(() => liveReader.searchStructured(badPrefix)).toThrow(prefixOnly);

      const whole = ["paid family"];
      expect(await http.complete("articles", "paid fam")).toEqual(whole);
      expect(liveReader.complete("paid fam")).toEqual(whole);
      const completions = async (query: string, body?: object) => {
        const url = `http://127.0.0.1:${httpPort}/indexes/articles/complete${query}`;
        const r = await fetch(url, body && { method: "POST", body: JSON.stringify(body) });
        return [r.status, await r.json()] as [number, { completions?: string[]; error?: string }];
      };
      expect(await completions("?q=paid+fam&limit=1")).toEqual([200, { completions: whole }]);
      expect(await completions("", { q: "paid fam" })).toEqual([200, { completions: whole }]);
      expect(await completions("?q=paid+fam+")).toEqual([200, { completions: [] }]);
      expect(await completions("?q=fam&tenant_id=12345")).toEqual([200, { completions: [] }]);
      expect((await completions("?q=pa&limit=1"))[1].completions).toHaveLength(1);
      for (const [query, body, why] of [
        ["", undefined, "missing required query parameter `q`"],
        ["?q=fam&facets=1", undefined, "unknown query parameter `facets`"],
        ["?q=fam&suggest_spelling=1", undefined, "unknown query parameter `suggest_spelling`"],
        ["?q=fam&limt=1", undefined, "did you mean `limit`?"],
        ["", { q: "fam", limt: 1 }, "did you mean `limit`?"],
        ["", { q: "fam", suggest_spelling: true }, "unknown field `suggest_spelling`"],
        ["", { limit: 1 }, "missing field `q`"],
        ["", { query: "fam" }, "did you mean `q`?"],
        ["?query=fam", undefined, "unknown query parameter `query`; did you mean `q`?"],
      ] as [string, object | undefined, string][]) {
        const [status, { error }] = await completions(query, body);
        expect([status, error]).toEqual([400, expect.stringContaining(why)]);
      }
      expect(await refusal({ q: "family", limt: 5 })).toBe(
        "invalid search JSON: unknown field `limt`; did you mean `limit`?",
      );
      // A list of states is right, though only after its translation.
      const filter = { status: ["active", "new"] };
      for (const slip of [
        { q: "family", filter, limt: 5 },
        { q: "family", limt: 5, filter },
      ]) {
        expect(await refusal(slip)).toContain("did you mean `limit`?");
      }
      expect((await post({ q: "family", filter, limit: 5 }))[0]).toBe(200);
      // A wrong type is named, not the list beside it.
      const type = 'invalid search JSON: invalid type: string "five", expected usize at line 1';
      expect(await refusal({ q: "family", filter, limit: "five" })).toStartWith(type);
      // Also when both would have the same text.
      expect(await refusal({ filter, q: ["family"] })).toStartWith(
        "invalid search JSON: invalid type: sequence, expected a string at line 1",
      );
      // Inside a structured query, a slip gets the same help.
      const query = { kind: "phrase", terms: ["paid", "leave"], slpo: 1 };
      const slop = "invalid search JSON: unknown field `slpo`; did you mean `slop`?";
      expect(await refusal({ query })).toBe(slop);
      expect(await refusal({ query, filter })).toBe(slop);
      expect(await refusal({ query: { kind: "phrase", terms: "paid" } })).toContain(
        'invalid type: string "paid", expected a sequence',
      );
      expect(await refusal({ query: { kind: "phrse", terms: [] } })).toContain("`phrse`");
      expect(await refusal({ query: 5 })).toContain("expected a string or a structured query");
      const batch = async (body: object) => {
        const to = `http://127.0.0.1:${httpPort}/indexes/articles/msearch`;
        const r = await fetch(to, { method: "POST", body: JSON.stringify(body) });
        return ((await r.json()) as { error?: string }).error;
      };
      const wrong = [
        { q: "family", filter },
        { q: "family", limt: 5 },
      ];
      for (const body of [wrong, { requests: wrong }]) {
        expect(await batch(body)).toBe(
          "msearch requests[1]: invalid search JSON: unknown field `limt`; did you mean `limit`?",
        );
      }
      expect(await batch([{ query }])).toBe(`msearch requests[0]: ${slop}`);
      expect(await batch({ request: [] })).toContain("invalid msearch JSON");
      // Names the wrong value, not the list of states, which is right.
      const five = await batch([{ filter, limit: "five", q: "family" }]);
      expect(five).toContain(
        'msearch requests[0]: invalid search JSON: invalid type: string "five"',
      );
      const full = Array.from({ length: 127 }, () => ({ q: "family" }));
      expect(await batch([...full, { limt: 5 }])).toContain("msearch requests[127]");
      const strange = await refusal({ q: "family", something_else: 5 });
      expect(strange).toContain("expected one of");
      expect(strange).toContain('"infix_terms"');
      await http.createIndex("mapped", { schema: { fields: { account_id: "customer" } } });
      const refusedGet = async (index: string, option: string) => {
        const url = `http://127.0.0.1:${httpPort}/indexes/${index}/search?q=family&${option}`;
        return ((await (await fetch(url)).json()) as { error?: string }).error;
      };
      for (const index of ["articles", "mapped"]) {
        for (const [slip, right] of [
          ["ofset", "offset"],
          ["exact_total", "need_exact_total"],
          ["sort_by", "sort"],
          ["need_facets", "facets"],
          ["field_weights", "weights"],
          ["proximity", "enable_proximity_boost"],
          ["snippets", "highlight"],
          ["query", "q"],
        ]) {
          expect(await refusedGet(index, `${slip}=5`)).toBe(
            `unknown query parameter \`${slip}\`; did you mean \`${right}\`?`,
          );
        }
      }
      expect(await refusedGet("articles", "sort=year:desc")).toContain("`sort` names `year:desc`");
      expect(await refusedGet("mapped", "account_id=7")).toBeUndefined();
      expect(await refusedGet("mapped", "acount_id=7")).toContain("did you mean `account_id`?");
      expect(await refusedGet("mapped", "something_else=7")).toContain(
        "unknown query parameter `something_else` (use q, limit",
      );
      await http.deleteIndex("mapped");

      // Invalid numeric filter returns 400 (never silently drops filter!)
      const badFilter = await fetch(
        `http://127.0.0.1:${httpPort}/indexes/articles/search?q=family&tenant_id=abc`,
      );
      expect(badFilter.status).toBe(400);

      const dupRes = await fetch(`http://127.0.0.1:${httpPort}/indexes/articles`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: "{}",
      });
      expect(dupRes.status).toBe(409);

      for (const limit of [-5, 1.5, NaN]) {
        expect(() => liveReader.search("family", { limit })).toThrow("expected usize");
        await expect(http.search("articles", "family", { limit })).rejects.toThrow(
          "expected usize",
        );
      }

      // 8. New APIs: GET /, offset, include_docs, getDocs, deleteBatch, native msearch, fail-closed 400s
      const withParameter = await fetch(`${base}/indexes/articles/documents?mode=segment`, {
        method: "POST",
        body: '{"id":12}',
      });
      expect([withParameter.status, await withParameter.json()]).toEqual([
        400,
        expect.objectContaining({ error: "unknown query parameter `mode`" }),
      ]);
      const rootInfo = await fetch(`http://127.0.0.1:${httpPort}/`);
      expect(rootInfo.status).toBe(200);

      await http.upsert("articles", [
        {
          id: 10,
          tenant_id: 7,
          category: "law",
          status: "active",
          year: 2026,
          code: "SEG-10",
          title: "Family Medical Act",
          body: "Doc ten.",
        },
        {
          id: 11,
          tenant_id: 7,
          category: "law",
          status: "active",
          year: 2026,
          code: "SEG-11",
          title: "Family Leave Addendum",
          body: "Doc eleven.",
        },
      ]);

      const withDocs = await http.search("articles", "family", {
        limit: 2,
        offset: 1,
        include_docs: true,
        need_exact_total: true,
      });
      expect(withDocs.total_hits).toBe(3);
      expect(withDocs.hits.length).toBe(2);
      expect(withDocs.hits[0]?.doc?.id).toBe(withDocs.hits[0]?.id);

      const batchDocs = await http.getDocs("articles", [1, 10, 999_999]);
      expect(batchDocs.map((d) => d?.id ?? null)).toEqual([1, 10, null]);
      expect(liveReader.getDocs([1, 10, 999_999]).map((d) => d?.id ?? null)).toEqual([1, 10, null]);

      // More IDs than one call takes, and two documents that are too large for one answer.
      await http.createIndex("large");
      await http.upsert(
        "large",
        [1, 2].map((id) => ({ id, body: "large ".repeat(1_500_000) })),
      );
      const asked = [1, ...Array<number>(1500).fill(7), 2, 1];
      const large = await http.getDocs("large", asked);
      expect(large.map((d) => d?.id ?? 7)).toEqual(asked);
      expect(await http.getDocs("large", [])).toEqual([]);
      const raw = (ids: number[]) =>
        fetch(`http://127.0.0.1:${httpPort}/indexes/large/documents/get`, {
          method: "POST",
          body: JSON.stringify({ ids }),
        });
      for (const [ids, status, code, text] of [
        [[1, 2], 413, "answer_too_large", "more than 16 MiB"],
        [[1, 1], 413, "answer_too_large", "more than 16 MiB"],
        [Array<number>(1001).fill(7), 400, "batch_too_large", "at most 1000 documents"],
        [Array<number>(5000).fill(7), 400, "batch_too_large", "at most 1000 documents"],
      ] as const) {
        const res = await raw([...ids]);
        expect([res.status, (await res.clone().json()) as { code: string }]).toMatchObject([
          status,
          { code },
        ]);
        expect(await res.text()).toContain(text);
      }
      expect((await raw([2])).status).toBe(200);
      // The limit is on the answer: a stored field is in it once, and a quotation mark is two bytes.
      await http.upsert(
        "large",
        [3, 4].map((id) => ({ id, body: '"'.repeat(5 << 20) })),
      );
      expect((await raw([3, 4])).status).toBe(413);
      expect((await raw([3])).status).toBe(200);
      const parts = { summary: "text", description: "text" } as const;
      await http.createIndex("kept", { schema: { fields: parts } });
      const kept = [1, 2].map((id) => ({ id, summary: "short", description: "a".repeat(5 << 20) }));
      await http.upsert("kept", kept);
      const both = await fetch(`http://127.0.0.1:${httpPort}/indexes/kept/documents/get`, {
        method: "POST",
        body: '{"ids":[2,7,1]}',
      });
      expect(both.status).toBe(200);
      expect(await both.json()).toEqual({ ok: true, docs: [kept[1], null, kept[0]] });
      await http.deleteIndex("kept");
      const tooLong = http.search("large", "a".repeat(5 << 20));
      await expect(tooLong).rejects.toMatchObject({ status: 413, code: "payload_too_large" });
      await expect(tooLong).rejects.toThrow("4 MiB at most");
      await http.deleteIndex("large");

      const nativeBatch = liveReader.msearch([
        { q: "family", limit: 2, offset: 1, include_docs: true },
        { q: "pretty", limit: 2 },
      ]);
      expect(nativeBatch.results.length).toBe(2);
      expect(nativeBatch.results[0]?.hits[0]?.doc).toBeDefined();
      expect(nativeBatch.results[1]?.hits[0]?.id).toBe(3);

      await http.delete("articles", [10, 11]);
      expect(liveReader.getDoc(10)).toBeNull();
      expect(liveReader.getDoc(11)).toBeNull();

      // Fail-closed unknown GET query param & unknown JSON filter key
      const unknownParam = await fetch(
        `http://127.0.0.1:${httpPort}/indexes/articles/search?q=family&tenant=7`,
      );
      expect(unknownParam.status).toBe(400);
      const unknownFilterKey = await fetch(`http://127.0.0.1:${httpPort}/indexes/articles/search`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "family", filter: { tenant: 7 } }),
      });
      expect(unknownFilterKey.status).toBe(400);

      // Fail-closed unknown document field returns 400 instead of silently dropping data
      const unknownDocField = await fetch(
        `http://127.0.0.1:${httpPort}/indexes/articles/documents`,
        {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ id: 9999, title: "Test", author: "Alice" }),
        },
      );
      expect(unknownDocField.status).toBe(400);

      // Safe-integer ID guard rejects > 2^53 - 1
      expect(() => liveReader.getDoc(Number.MAX_SAFE_INTEGER + 1)).toThrow(RangeError);

      // Static Bun export condition (`native-bun.ts`) matches `native.ts` behavior identically
      expect(BunNativeIndex.version()).toBe(TalonNativeIndex.version());
      expect(BunNativeIndex.buildInfo()).toEqual(TalonNativeIndex.buildInfo());
      const bunReader = BunNativeIndex.openReadOnlyLive(path.join(tmpDir, "data", "articles"));
      try {
        const bunRes = bunReader.search("family", { limit: 5, need_exact_total: true });
        expect(bunRes.total_hits).toBe(1);
        expect(bunRes.hits[0]?.id).toBe(1);

        // Writer health is omitted when unset and exposed losslessly (>2^53 source_lsn) when published to state.shm
        expect(liveReader.stats().writer_health).toBeUndefined();
        expect(bunReader.stats().writer_health).toBeUndefined();
        expect((await http.stats("articles")).writer_health).toBeUndefined();

        const shmPath = path.join(tmpDir, "data", "articles", "state.shm");
        const shmBuf = Buffer.alloc(40);
        shmBuf.writeBigUInt64LE(1n, 0); // ready
        shmBuf.writeBigUInt64LE(1_700_000_005_000n, 8); // heartbeat_ms
        shmBuf.writeBigUInt64LE(1_700_000_004_000n, 16); // last_sync_ms
        shmBuf.writeBigUInt64LE(9_007_199_254_741_523n, 24); // source_lsn (> Number.MAX_SAFE_INTEGER)
        shmBuf.writeBigUInt64LE(2n, 32); // even health_seq
        const fd = fs.openSync(shmPath, "r+");
        try {
          fs.writeSync(fd, shmBuf, 0, 40, 24);
        } finally {
          fs.closeSync(fd);
        }
        const readyState: WriterHealthState = "ready";
        const bunReadyState: BunWriterHealthState = readyState;
        const expectedHealth: WriterHealth = {
          state: bunReadyState,
          heartbeat_ms: 1_700_000_005_000,
          last_sync_ms: 1_700_000_004_000,
          source_lsn: "9007199254741523",
        };
        const expectedBunHealth: BunWriterHealth = expectedHealth;
        expect(liveReader.stats().writer_health).toEqual(expectedHealth);
        expect(bunReader.stats().writer_health).toEqual(expectedBunHealth);
        expect((await http.stats("articles")).writer_health).toEqual(expectedHealth);
      } finally {
        bunReader.close();
      }
    } finally {
      liveReader.close();
    }

    // 9. Heterogeneous POST /msearch via msearchIndexes across TCP and Unix socket
    await http.createIndex("catalog", {
      schema: {
        fields: {
          sku: "text_id",
          name: "title",
          brand: "filter",
          price: "number",
        },
        language: "german",
      },
    });
    await http.upsert("catalog", [
      { sku: "sku-1", name: "Häuser Buch", brand: "Nord", price: 19.5 },
    ]);
    for (const client of [http, httpUds]) {
      const het = await client.msearchIndexes([
        { index: "articles", q: "family", filter: { tenant_id: 7 }, include_docs: true },
        { index: "catalog", q: "haus", filter: { brand: "Nord" }, include_docs: true },
      ]);
      expect(het.results).toHaveLength(2);
      expect(het.results[0]?.hits[0]?.id).toBe(1);
      expect(het.results[1]?.hits[0]?.id).toBe("sku-1");
      expect(het.results[1]?.hits[0]?.doc?.["brand"]).toBe("Nord");
    }
    await expect(
      http.msearchIndexes([{ index: "does-not-exist", q: "family" }]),
    ).rejects.toMatchObject({ status: 404, code: "index_not_found" });
    await http.deleteIndex("catalog");

    // 10. Atomic index aliases (listAliases, setAlias, swap, deleteAlias, collision guards)
    expect(await http.listAliases()).toEqual({});
    await http.createIndex("articles_v2", {
      schema: { fields: { title: "title", body: "text" } },
    });
    await http.upsert("articles_v2", { id: 99, title: "Lantern Guide", body: "Solar lantern." });
    const createdAlias = await http.setAlias("live", "articles");
    expect(createdAlias).toEqual({
      ok: true,
      alias: "live",
      index: "articles",
      previous: null,
    });
    expect(await httpUds.listAliases()).toEqual({ live: "articles" });
    expect((await http.search("live", "family")).hits[0]?.id).toBe(1);
    expect((await http.stats("live")).name).toBe("articles");
    await expect(http.deleteIndex("articles")).rejects.toMatchObject({
      status: 409,
      code: "index_has_aliases",
    });
    await expect(http.deleteIndex("live")).rejects.toMatchObject({
      status: 409,
      code: "is_alias",
    });
    const swappedAlias = await http.setAlias("live", "articles_v2");
    expect(swappedAlias).toEqual({
      ok: true,
      alias: "live",
      index: "articles_v2",
      previous: "articles",
    });
    expect((await httpUds.search("live", "lantern")).hits[0]?.id).toBe(99);
    // Sync started through an alias stays on `/indexes/<alias>/...` for begin, batch, and commit
    // (compatible with reverse proxies scoped to the alias) while remaining pinned to the
    // originating physical index across a mid-sync alias swap.
    const proxyPaths: string[] = [];
    const proxy = Bun.serve({
      hostname: "127.0.0.1",
      port: 0,
      async fetch(req) {
        const url = new URL(req.url);
        proxyPaths.push(`${req.method} ${url.pathname}`);
        if (!url.pathname.startsWith("/indexes/live/sync")) {
          return new Response(
            JSON.stringify({ ok: false, code: "forbidden", error: "alias-only proxy" }),
            { status: 403, headers: { "content-type": "application/json" } },
          );
        }
        return fetch(`http://127.0.0.1:${httpPort}${url.pathname}${url.search}`, {
          method: req.method,
          headers: req.headers,
          body: req.method === "GET" || req.method === "HEAD" ? undefined : await req.arrayBuffer(),
        });
      },
    });
    try {
      const proxied = new TalonHttpClient({ baseUrl: `http://127.0.0.1:${proxy.port}` });
      const syncRows = async function* () {
        yield { id: 99, title: "Lantern Guide", body: "Solar lantern." };
        await http.setAlias("live", "articles");
        yield { id: 100, title: "Camp Stove", body: "Portable stove." };
      };
      const syncReport = await proxied.sync("live", syncRows());
      expect(syncReport).toEqual({ written: 1, unchanged: 1, deleted: 0 });
      expect(proxyPaths.length).toBeGreaterThanOrEqual(3);
      for (const entry of proxyPaths) {
        expect(entry).toMatch(/^(POST|DELETE) \/indexes\/live\/sync(\/|$)/);
      }
    } finally {
      await proxy.stop(true);
    }
    expect((await http.stats("articles_v2")).documents).toBe(2);
    expect(await http.getDoc("articles", 100)).toBeNull();
    expect((await http.deleteAlias("live")).ok).toBe(true);
    expect(await http.listAliases()).toEqual({});
    await http.deleteIndex("articles_v2");

    // 10. Delete index cleanly
    const delIdx = await http.deleteIndex("articles");
    expect(delIdx.ok).toBe(true);
    expect(await http.listIndexes()).toEqual([]);
  });
});

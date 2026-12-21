import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { createTalonHandler, createTalonNodeHandler } from "../src/handler.ts";
import { TalonNativeIndex } from "../src/native.ts";
import type { SearchResponse } from "../src/types.ts";

let tmpDir = "";
let index: TalonNativeIndex;

describe("talonsearch/handler (Fetch + Node adapters)", () => {
  beforeAll(() => {
    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_handler_test_"));
    index = TalonNativeIndex.createEmpty(path.join(tmpDir, "docs"));
    index.upsertBatch([
      {
        id: 1,
        tenant_id: 7,
        category: "law",
        status: "active",
        year: 2025,
        code: "LAW-001",
        title: "Paid Family Leave",
        body: "Tenant 7 paid family leave benefit.",
      },
      {
        id: 2,
        tenant_id: 99,
        category: "law",
        status: "active",
        year: 2025,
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

    // 4. POST structured phrase with highlight_body
    const postResp = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          query: { kind: "phrase", terms: ["family", "leave"], highlight_body: true },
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
    const badGetFilter = await handler(
      new Request("http://localhost/search?q=leave&tenant_id=notanumber"),
    );
    expect(badGetFilter.status).toBe(400);
    const badPostFilter = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "leave", filter: { tenant_id: "7" } }),
      }),
    );
    expect(badPostFilter.status).toBe(400);

    // 7. GET ?highlight_body=true returns highlighted term snippets
    const snipGet = await handler(
      new Request("http://localhost/search?query=family&highlight_body=true"),
    );
    expect(snipGet.status).toBe(200);
    const snipData = (await snipGet.json()) as SearchResponse;
    expect(snipData.hits[0]?.snippet).toContain("<mark>family</mark>");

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

    // 9. GET parity for sort_by, custom snippet tags, field weights, and fail-closed POST types
    const getExtended = await handler(
      new Request(
        "http://localhost/search?q=family&sort_by=id:desc&highlight_body=true&highlight_pre=[[&highlight_post=]]&w_title=5&w_body=1",
      ),
    );
    expect(getExtended.status).toBe(200);
    const getExtendedData = (await getExtended.json()) as SearchResponse;
    expect(getExtendedData.hits[0]?.snippet).toContain("[[");

    const badGetSort = await handler(new Request("http://localhost/search?q=family&sort_by=bogus"));
    expect(badGetSort.status).toBe(400);
    const badPostBool = await handler(
      new Request("http://localhost/search", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ q: "family", need_facets: "true" }),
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
  });

  test("createTalonNodeHandler works over real node:http server", async () => {
    const nodeHandler = createTalonNodeHandler(index, {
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
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });
});

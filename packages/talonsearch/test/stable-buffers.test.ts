import { afterAll, expect, test } from "bun:test";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { TalonNativeIndex as BunNativeIndex } from "../src/native-bun.ts";
import * as core from "../src/native-core.ts";
import { TalonNativeIndex } from "../src/native.ts";

const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_buffers_"));
afterAll(() => fs.rmSync(tmpDir, { recursive: true, force: true }));

// Bun compiles hot code after thousands of calls and may then move a small typed array, whose
// address the engine still holds. Searches would go on using an older query or filter.
for (const [name, Index] of [
  ["native", TalonNativeIndex],
  ["native-bun", BunNativeIndex],
] as const) {
  test(`${name}: every search uses its own query and filters, however many ran before`, () => {
    using index = Index.openOrCreate(path.join(tmpDir, name));
    index.upsert([
      { id: 1, title: "alpha", status: "open", category: "a" },
      { id: 2, title: "beta", status: "shut", category: "b" },
    ]);
    const cases = [
      { q: "alpha", want: 1 },
      { q: "beta", want: 2 },
      { q: "*", filter: { status: "open" }, want: 1 },
      { q: "*", filter: { status: "shut" }, want: 2 },
      { q: "*", filter: { category: "a" }, want: 1 },
      { q: "*", filter: { category: "b" }, want: 2 },
    ];
    for (let i = 0; i < 120_000; i++) {
      const c = cases[Math.floor(i / 5000) % cases.length] ?? cases[0]!;
      const r = c.filter ? index.search(c.q, { filter: c.filter }) : index.search(c.q);
      if (r.hits.length !== 1 || r.hits[0]?.id !== c.want) {
        throw new Error(
          `search ${i} (${JSON.stringify(c)}) returned ${JSON.stringify(r.hits.map((h) => h.id))}`,
        );
      }
    }
    expect(index.search("beta").total_hits).toBe(1);
  });

  test(`${name}: documents arrive whole when their source writes too, fails, or has large ones`, () => {
    using index = Index.openOrCreate(path.join(tmpDir, `${name}-from`));
    using other = Index.openOrCreate(path.join(tmpDir, `${name}-to`));
    const doc = (id: number) => ({ id, title: `title ${id}`, body: "é🙂".repeat(id * 50) });
    function* source() {
      for (let id = 1; id <= 200; id++) {
        other.upsert([doc(id), doc(id + 1000)]);
        yield doc(id);
      }
    }
    expect(index.upsert(source())).toBe(200);
    for (const id of [1, 2, 99, 200]) {
      expect(index.getDoc(id)).toMatchObject(doc(id));
      expect(other.getDoc(id + 1000)).toMatchObject(doc(id + 1000));
    }
    expect(index.stats().documents).toBe(200);
    expect(other.stats().documents).toBe(400);

    function* broken() {
      yield doc(300);
      throw new Error("source failed");
    }
    expect(() => index.upsert(broken())).toThrow("source failed");
    expect(index.getDoc(300)).toBeNull();
    expect(index.upsert([])).toBe(0);

    // More than one command holds, and one document that needs a larger buffer by itself.
    const large = [1, 2, 3, 4].map((id) => ({
      id,
      title: "large",
      body: `${id}é`.repeat(2 ** 21),
    }));
    expect(index.upsert(large)).toBe(4);
    for (const doc of large) {
      expect(index.getDoc(doc.id)?.body === doc.body).toBe(true);
    }
  });

  test(`${name}: sorts by ID and year, and refuses an unknown order`, () => {
    using index = Index.openOrCreate(path.join(tmpDir, `${name}-sort`));
    index.upsert([
      { id: 1, title: "alpha", year: 2024 },
      { id: 2, title: "alpha", year: 2022 },
      { id: 3, title: "alpha", year: 2023 },
    ]);
    const ids = (sort_by: string, more = {}) =>
      index.search("alpha", { sort_by: sort_by as "id_asc", ...more }).hits.map((h) => h.id);
    expect(ids("id_asc")).toEqual([1, 2, 3]);
    expect(ids("id_desc")).toEqual([3, 2, 1]);
    expect(ids("year_desc")).toEqual([1, 3, 2]);
    expect(ids("year_asc")).toEqual([2, 3, 1]);
    for (const bad of ["newest", "toString", "constructor"]) {
      expect(() => ids(bad)).toThrow(bad);
      expect(() => ids(bad, { enable_proximity_boost: false })).toThrow(bad);
    }
  });

  test(`${name}: a filter means the same with JSON and without`, () => {
    // JSON for `limit` 257.
    const values: unknown[] = [undefined, null, "", " ", "active", "acme", "7", "2024", "a\0b"];
    values.push(0, 7, 2024, -1, 2 ** 32, 1.5, NaN, Infinity, 7n, true, false, () => 7, Symbol("s"));
    values.push([], [7], ["active"], [null], {}, { not: "active" }, { min: 2024 }, { min: null });
    const keys = ["tenant_id", "tenant_ids", "status", "statuses", "category", "year"];
    keys.push("year_min", "year_max", "customer", "account", "kind", "nothing");
    const mapped = { title: "name", tenant_id: "account", category: "customer" };
    for (const [n, fields] of [{}, mapped].entries()) {
      const own = (slot: string): string => (fields as Record<string, string>)[slot] ?? slot;
      using index = Index.openOrCreate(path.join(tmpDir, `${name}-filters-${n}`), {
        schema: { fields },
      });
      const rows = [
        ["active", "acme", 7],
        ["acme", "active", 8],
        ["", "", 0],
        ["true", "7", 1],
      ];
      index.upsert(
        rows.map(([status, category, tenant], id) => ({
          id,
          [own("title")]: "alpha",
          [own("status")]: status,
          [own("category")]: category,
          [own("tenant_id")]: tenant,
          year: 2023 + (id % 2),
        })) as never[],
      );
      const outcome = (
        filter: unknown,
        limit: number,
        sort_by: "relevance" | "id_asc",
      ): unknown => {
        try {
          const r = index.search("alpha", { filter: filter as object, limit, sort_by });
          // JSON has fewer digits.
          return [r.total_hits, r.hits.map((h) => [h.id, Math.fround(h.score)])];
        } catch (e) {
          return String(e);
        }
      };
      const filters: unknown[] = keys.flatMap((key) => values.map((v) => ({ [key]: v })));
      filters.push(undefined, null, {});
      class Scope {
        tenant_id = 7;
      }
      const none = ["", "status", 0, 7, 0n, NaN, true, false, [], [7], () => 7, Symbol("s")];
      const objects = [new Map([["tenant_id", 7]]), new Set(), new Scope(), Object.create({})];
      for (const filter of [...none, ...objects] as object[]) {
        for (const limit of [256, 257]) {
          expect(outcome(filter, limit, "relevance")).toContain("`filter` must be a plain object");
        }
        expect(() => index.msearch([{ q: "alpha", filter }])).toThrow("must be a plain object");
        const all = { query: { kind: "match_all" as const }, filter };
        expect(() => index.searchStructured(all)).toThrow("must be a plain object");
      }
      filters.push({ tenant_id: 7, category: null }, { status: "acme", year_min: null });
      for (const filter of filters) {
        for (const sort of ["relevance", "id_asc"] as const) {
          const [fast, slow] = [outcome(filter, 256, sort), outcome(filter, 257, sort)];
          expect({ n, filter, sort, found: fast }).toEqual({ n, filter, sort, found: slow });
        }
      }
      if (n > 0) {
        expect(outcome({ category: null }, 256, "relevance")).toContain("cannot be null");
      }
    }
  });

  test(`${name}: long queries and filters reach the engine whole`, () => {
    using index = Index.openOrCreate(path.join(tmpDir, `${name}-long`));
    const [a, b] = ["a".repeat(300), "b".repeat(300)];
    index.upsert([
      { id: 1, title: "alpha", status: a, category: b },
      { id: 2, title: "beta", status: b, category: a },
    ]);
    const rest = Array.from({ length: 80 }, (_, i) => ` | none${i}`).join("");
    for (let i = 0; i < 20_000; i++) {
      const first = i % 2 === 0;
      const filter = i % 3 === 0 ? { status: first ? a : b } : { category: first ? b : a };
      const r = index.search((first ? "alpha" : "beta") + rest, { filter });
      if (r.hits.length !== 1 || r.hits[0]?.id !== (first ? 1 : 2)) {
        throw new Error(`search ${i} returned ${JSON.stringify(r.hits)}`);
      }
    }
    expect(index.search(`beta${rest}`).hits[0]?.id).toBe(2);
  });
}

test("keepAlive reads every buffer it is given", () => {
  const [one, two] = [new Uint8Array([1]), new Uint8Array([2])];
  const reads = (...buffers: Uint8Array[]) => {
    const before = core.bytesRead;
    core.keepAlive(...buffers);
    return core.bytesRead - before;
  };
  expect(reads(one, two) - reads(two)).toBe(reads(one));
  expect(reads(two, one)).toBe(reads(one, two));
});

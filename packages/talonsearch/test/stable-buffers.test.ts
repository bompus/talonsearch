import { afterAll, expect, test } from "bun:test";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { TalonNativeIndex as BunNativeIndex } from "../src/native-bun.ts";
import * as core from "../src/native-core.ts";
import { TalonNativeIndex } from "../src/native.ts";
import type { AnyDoc, Filter } from "../src/types.ts";

const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_buffers_"));
afterAll(() => fs.rmSync(tmpDir, { recursive: true, force: true }));

// Bun compiles hot code after thousands of calls and may then move a small typed array, whose
// address the engine still holds. Searches would go on using an older query or filter.
for (const [name, Index] of [
  ["native", TalonNativeIndex],
  ["native-bun", BunNativeIndex],
] as const) {
  test(`${name}: every search uses its own query and filters, however many ran before`, () => {
    const fields = { title: "title", shop: "customer" } as const;
    using index = Index.openOrCreate(path.join(tmpDir, name), { schema: { fields } });
    index.upsert([
      { id: 1, title: "alpha", shop: 1 },
      { id: 2, title: "beta", shop: 2 },
    ]);
    const cases = [
      { q: "alpha", want: 1 },
      { q: "beta", want: 2 },
      { q: "*", filter: { shop: 1 }, want: 1 },
      { q: "*", filter: { shop: 2 }, want: 2 },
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

  test(`${name}: a filter means the same with JSON and without`, () => {
    // JSON for `limit` 257.
    const values: unknown[] = [undefined, null, "", " ", "active", "acme", "7", "2024", "a\0b"];
    values.push(0, 7, 2024, -1, 2 ** 32, 1.5, NaN, Infinity, 7n, true, false, () => 7, Symbol("s"));
    values.push([], [7], ["active"], [null], {}, { not: "active" }, { min: 2024 }, { min: null });
    const names = ["shop", "status", "year", "made", "title", "nothing"];
    const list = { status: "filter", title: "title", year: "number", made: "date" } as const;
    for (const [n, fields] of [list, { ...list, shop: "customer" as const }].entries()) {
      using index = Index.openOrCreate<AnyDoc>(path.join(tmpDir, `${name}-filters-${n}`), {
        schema: { fields },
      });
      const rows = [
        ["active", 7],
        ["acme", 8],
        ["", 0],
        ["true", 1],
      ] as const;
      index.upsert(
        rows.map(([status, shop], id) => ({
          id,
          title: "alpha",
          status,
          year: 2023 + (id % 2),
          made: `${2023 + (id % 2)}-05-01`,
          ...(n > 0 && { shop }),
        })),
      );
      const outcome = (filter: unknown, limit: number): unknown => {
        try {
          const r = index.search("alpha", { filter: filter as Filter, limit });
          // JSON has fewer digits.
          return [r.total_hits, r.hits.map((h) => [h.id, Math.fround(h.score)])];
        } catch (e) {
          return String(e);
        }
      };
      const filters: unknown[] = names.flatMap((key) => values.map((v) => ({ [key]: v })));
      filters.push(undefined, null, {});
      class Scope {
        shop = 7;
      }
      const none = ["", "status", 0, 7, 0n, NaN, true, false, [], [7], () => 7, Symbol("s")];
      const objects = [new Map([["shop", 7]]), new Set(), new Scope(), Object.create({})];
      for (const filter of [...none, ...objects] as Filter[]) {
        for (const limit of [256, 257]) {
          expect(outcome(filter, limit)).toContain("`filter` must be a plain object");
        }
        expect(() => index.msearch([{ q: "alpha", filter }])).toThrow("must be a plain object");
        const all = { query: { kind: "match_all" as const }, filter };
        expect(() => index.searchStructured(all)).toThrow("must be a plain object");
      }
      filters.push({ shop: 7, status: null }, { status: "acme", year: { min: null } });
      for (const filter of filters) {
        expect({ n, filter, found: outcome(filter, 256) }).toEqual({
          n,
          filter,
          found: outcome(filter, 257),
        });
      }
      expect(outcome({ status: null }, 256)).toContain("filter `status`");
      expect(outcome({ shop: 7 }, 256)).toEqual(
        n > 0 ? [1, [[0, expect.any(Number)]]] : expect.stringContaining("filter field `shop`"),
      );
    }
  });

  test(`${name}: long queries reach the engine whole`, () => {
    using index = Index.openOrCreate(path.join(tmpDir, `${name}-long`));
    index.upsert([
      { id: 1, title: "alpha" },
      { id: 2, title: "beta" },
    ]);
    const rest = Array.from({ length: 80 }, (_, i) => ` | none${i}`).join("");
    for (let i = 0; i < 20_000; i++) {
      const first = i % 2 === 0;
      const r = index.search((first ? "alpha" : "beta") + rest);
      if (r.hits.length !== 1 || r.hits[0]?.id !== (first ? 1 : 2)) {
        throw new Error(`search ${i} returned ${JSON.stringify(r.hits)}`);
      }
    }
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

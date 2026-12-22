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

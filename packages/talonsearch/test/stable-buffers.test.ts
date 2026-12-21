import { afterAll, expect, test } from "bun:test";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { TalonNativeIndex as BunNativeIndex } from "../src/native-bun.ts";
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
}

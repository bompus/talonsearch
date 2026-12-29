// Compare a first page and an exact count before and after updating 1% of the documents.
// Run after bun run build:native, with bun run bench:growth.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { TalonNativeIndex } from "../packages/talonsearch/src/native-bun.ts";
import { measureP50 } from "./measure.ts";

// More words than the 32 remembered counts. Each occurs in about one document in 16.
const words = Array.from({ length: 64 }, (_, i) => `sample${i}`);

function measure(n: number) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "growth-"));
  try {
    const file = path.join(dir, "docs.jsonl");
    const fields = { title: "title", status: "filter", year: "number", price: "number" } as const;
    for (let first = 0; first < n; first += 1000) {
      const lines = Array.from({ length: 1000 }, (_, at) => {
        const id = first + at + 1;
        return JSON.stringify({
          id,
          title: [
            id % 7 ? "work" : "leave",
            id % 5 ? "time" : "paid",
            ...[0, 1, 2, 3].map((k) => words[(id + k) % words.length]),
          ].join(" "),
          status: id % 3 ? "active" : "draft",
          year: 2000 + (id % 100),
          price: (id * 7919) % 100000,
        });
      });
      fs.appendFileSync(file, lines.join("\n") + "\n");
    }
    const ix = TalonNativeIndex.buildAndOpen(file, path.join(dir, "index"), { schema: { fields } });
    try {
      const rows = new Map<string, number>();
      const sample = (prefix: string) => {
        const time = (name: string, run: () => unknown) =>
          rows.set(prefix + name, measureP50(run, 100, 300));
        time("word", () => ix.search("leave", { limit: 10 }));
        let next = 0;
        time("changing word", () =>
          ix.search(words[next++ % words.length]!, { limit: 10, need_exact_total: true }),
        );
        time("exclude", () => ix.search("leave", { limit: 10, exclude_terms: ["paid"] }));
        time("IDs", () => ix.searchIds("leave", { limit: 100 }));
        time("newest", () => ix.search("leave", { limit: 10, sort: ["-year", "id"] }));
        for (const need_exact_total of [false, true]) {
          const options = { limit: 10, need_exact_total };
          const suffix = need_exact_total ? " exact" : "";
          time("year" + suffix, () =>
            ix.search("leave", { ...options, filter: { year: { min: 2050 } } }),
          );
          let min = need_exact_total ? 1000 : 0;
          time("new price" + suffix, () =>
            ix.search("leave", { ...options, filter: { price: { min: ++min, max: min + 50000 } } }),
          );
          time("phrase" + suffix, () => ix.search('"leave time"', options));
        }
      };
      sample("");
      const changes = Array.from({ length: n / 100 }, (_, i) => ({
        id: 1 + ((i * 7919) % n),
        status: "updated",
      }));
      if (ix.update(changes).count !== changes.length) {
        throw new Error("Some updates failed");
      }
      ix.flush();
      sample("updated ");
      return rows;
    } finally {
      ix.close();
    }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}
// Warm up the client before timing either size.
measure(10000);
const level = ["word", "exclude", "year", "phrase"];
const limits = new Map<string, number>([
  ["year exact", 2],
  ["updated year exact", 5],
]);
for (const name of level) {
  limits.set(name, 2);
  limits.set("updated " + name, 2);
}
const runs = Array.from({ length: 3 }, () => ({
  small: measure(30000),
  large: measure(300000),
}));
console.log("Query\t30k ms\t300k ms\tGrowth");
for (const name of runs[0]!.small.keys()) {
  const samples = runs.map(({ small, large }) => {
    const before = small.get(name)!;
    const after = large.get(name)!;
    return { before, after, growth: after / before };
  });
  const { before, after, growth } = samples.sort((a, b) => a.growth - b.growth)[1]!;
  console.log([name, before.toFixed(5), after.toFixed(5), growth.toFixed(2)].join("\t"));
  const limit = limits.get(name);
  if (limit !== undefined && growth > limit) {
    console.error(`${name} took more than ${limit} times as long with ten times as many documents`);
    process.exitCode = 1;
  }
}

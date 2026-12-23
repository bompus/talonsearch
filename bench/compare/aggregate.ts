// Medians over the rounds. Prints them with the spread between rounds and the number of matches each
// engine counted. usage: aggregate.ts <results dir> [--write] (puts them in bench/results/compare-10m.json)
import fs from "node:fs";
const dir = process.argv[2]!;
const RESULTS = `${import.meta.dir}/../results/compare-10m.json`;
const med = (x: number[]) => {
  const s = x.toSorted((a, b) => a - b);
  const m = s.length >> 1;
  return s.length % 2 ? s[m]! : (s[m - 1]! + s[m]!) / 2;
};
const round = (v: number, d: number) => Number(v.toFixed(d));
const rs = fs
  .readdirSync(dir)
  .filter((f) => f.endsWith(".json"))
  .map((f) => JSON.parse(fs.readFileSync(`${dir}/${f}`, "utf8")));
const Q = [
  "Q1_common",
  "Q2_stem",
  "Q3_or",
  "Q4_phrase",
  "Q5_infix",
  "Q6_rare",
  "Q7_acl",
  "Q8_fuzzy",
  "Q9_snippet",
  "Q10_freshness",
];
const ids: Record<string, string> = { talonsearch_server: "talonsearch_daemon" };
const ALL = [200_000, 1_000_000, 10_000_000];
const sizes = ALL.filter((docs) => rs.some((r) => r.docCount === docs)).map((docs) => ({
  docs,
  engines: [...new Set(rs.filter((r) => r.docCount === docs).map((r) => r.arm))]
    .sort()
    .map((arm) => {
      const g = rs.filter((r) => r.arm === arm && r.docCount === docs);
      const qs = (r: any) =>
        Q.map((k) => {
          const [found] = Object.keys(r.queries).filter(
            (n) => n.startsWith(`${k.split("_")[0]}_`) || n === k.split("_")[0],
          );
          if (!found) {
            throw new Error(`${r.arm} at ${r.docCount} has no ${k}`);
          }
          return r.queries[found];
        });
      const n = (f: (r: any) => number, d = 1) => round(med(g.map(f)), d);
      const p50Ms = Object.fromEntries(
        Q.map((k, i) => {
          const v = g.map((r) => {
            const q = qs(r)[i];
            return q.supported ? q.p50Ms : null;
          });
          return [k, v.some((x) => x === null) ? null : round(med(v), 4)];
        }),
      );
      const spread = Object.fromEntries(
        Q.map((k, i) => {
          const v = g.map((r) => qs(r)[i].p50Ms).filter(Boolean);
          return [k, v.length ? round(Math.max(...v) / Math.min(...v), 2) : null];
        }),
      );
      return {
        id: ids[arm] ?? arm,
        runs: g.length,
        buildSec: n((r) => r.build.totalSec, 3),
        indexDiskMB: n((r) => r.build.indexDiskMB, 2),
        memoryMB: n((r) => r.build.steadyRssMB),
        ownMemoryMB: n((r) => r.build.ownMB),
        p50Ms,
        spread,
        hits: Object.fromEntries(
          Q.map((k, i) => [k, [...new Set(g.map((r) => qs(r)[i].totalHits ?? null))]]),
        ),
      };
    }),
}));
for (const s of sizes) {
  console.log(`\n${s.docs}`);
  for (const e of s.engines) {
    console.log(
      e.id.padEnd(21),
      `${e.runs} runs, build ${e.buildSec}, ${e.indexDiskMB} MB, mem ${e.memoryMB}`,
      Q.map(
        (k) =>
          `${k.split("_")[0]} ${e.p50Ms[k]}${(e.spread as any)[k] > 1.3 ? `(x${(e.spread as any)[k]})` : ""}`,
      ).join(" "),
    );
  }
}
console.log("\nhit counts, engines that count in full");
for (const s of sizes) {
  for (const k of ["Q2_stem", "Q5_infix", "Q6_rare", "Q7_acl"]) {
    const by: Record<string, string[]> = {};
    for (const e of s.engines) {
      for (const h of e.hits[k] ?? []) {
        (by[String(h)] ??= []).push(e.id);
      }
    }
    console.log(s.docs, k, JSON.stringify(by));
  }
}
if (process.argv.includes("--write")) {
  const all = JSON.parse(fs.readFileSync(RESULTS, "utf8"));
  const names = (engines: { id: string }[]) =>
    engines
      .map((e) => e.id)
      .toSorted()
      .join(" ");
  const want = names(all.engines);
  if (sizes.length !== ALL.length || sizes.some((s) => names(s.engines) !== want)) {
    throw new Error(`--write needs all three sizes of each: ${want}`);
  }
  // Local time, as `date` prints it.
  all.date = new Date().toLocaleDateString("sv");
  all.sizes = sizes.map((s) => ({
    docs: s.docs,
    engines: s.engines.map(({ spread: _s, hits: _h, ...e }) => e),
  }));
  fs.writeFileSync(RESULTS, `${JSON.stringify(all, null, 2)}\n`);
}

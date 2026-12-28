// Scores the ranking of a TalonSearch build. README.md explains the method.
//   bun bench/quality/run.ts [--texts <folder>] [--out <file>]
//   bun bench/quality/run.ts compare <before.json> <after.json>
// Set TALONSEARCH_LIB_PATH to score another build of the native library.
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { TalonNativeIndex } from "../../packages/talonsearch/src/native-bun.ts";
import type { AnyDoc } from "../../packages/talonsearch/src/types.ts";
import { nativeLibFilename } from "../../packages/talonsearch/src/native-core.ts";
import { ensureReleaseNative } from "../measure.ts";
import { checkTexts, FORUMS, textsFolder } from "./download.ts";
import {
  causeTable,
  compareTable,
  interval,
  measure,
  MEASURES,
  resultTable,
  type Answer,
  type Results,
  type Row,
} from "./score.ts";
import { makeSearches, type Search } from "./searches.ts";
import { COMMON, family } from "./spelling.ts";
import { contains, readCollections, split, type Collection } from "./texts.ts";

const DEPTH = 100;

interface Hits {
  docs: number[];
  scores: number[];
}

/** The library to score. A path that does not exist is an error, not a reason to use another. */
function library(): string {
  const given = process.env["TALONSEARCH_LIB_PATH"];
  if (!given) {
    ensureReleaseNative();
  }
  const file = given ?? path.join(import.meta.dir, "../../target/release", nativeLibFilename());
  if (!fs.existsSync(file)) {
    throw new Error(`there is no library at ${file}; correct TALONSEARCH_LIB_PATH or leave it out`);
  }
  return fs.realpathSync(file);
}

/** Fails unless `lib` is the one TalonSearch library in this process. Needs Linux. */
function checkLoaded(lib: string): void {
  if (process.platform !== "linux") {
    console.error("cannot check here which library was loaded");
    return;
  }
  const loaded = new Set(
    fs
      .readFileSync("/proc/self/maps", "utf8")
      .split("\n")
      .map((line) => line.split(/\s+/).slice(5).join(" "))
      .filter((file) => file === lib || file.includes("talonsearch_ffi")),
  );
  if (loaded.size !== 1 || !loaded.has(lib)) {
    throw new Error(
      `expected only ${lib} to be loaded, found: ${[...loaded].join(", ") || "none"}`,
    );
  }
}

function build(c: Collection, folder: string, libPath: string): TalonNativeIndex<AnyDoc> {
  const jsonl = path.join(folder, `${c.name}.jsonl`);
  const fd = fs.openSync(jsonl, "w");
  for (let from = 0; from < c.docs.length; from += 2000) {
    const rows = c.docs.slice(from, from + 2000).map((doc, i) =>
      JSON.stringify({
        id: from + i + 1,
        title: doc.title,
        body: doc.body,
        ...(doc.customer > 0 && { tenant_id: doc.customer }),
        ...(doc.year > 0 && { year: doc.year }),
      }),
    );
    fs.writeSync(fd, `${rows.join("\n")}\n`);
  }
  fs.closeSync(fd);
  return TalonNativeIndex.buildAndOpen(jsonl, path.join(folder, c.name), {
    schema: { fields: { title: "title", body: "text", tenant_id: "customer", year: "number" } },
    threads: 8,
    libPath,
  });
}

/**
 * What stands in the way of the first right document. Counts words by the texts and the word forms
 * of spelling.ts, not by asking the engine. Each is a share of all searches of the kind:
 * - `not first`: a wrong document is first.
 * - `fewer words above`: and every document above has fewer of the search's words.
 * - `other form above`: and every document above has fewer of them in the form that was typed.
 * - `as good above`: and the first document has every word that the right one has, as typed.
 * - `title above`: and the first document has more of the words in its title.
 * - `more words below`: a document below the right one has more of the words, so putting documents
 *   with more words first would do harm.
 * - `close second`: the right document is first and the next one has at least 95% of its score.
 */
function causes(c: Collection, searches: Search[], hits: Hits[]): Record<string, number> {
  const { words, docs } = c;
  const numbers = (list: string[]) =>
    list.map((w) => words.number.get(w)).filter((n) => n !== undefined);
  const count = {
    "not first": 0,
    "fewer words above": 0,
    "other form above": 0,
    "as good above": 0,
    "title above": 0,
    "more words below": 0,
    "close second": 0,
  };
  searches.forEach((s, i) => {
    const { docs: found, scores } = hits[i] ?? { docs: [], scores: [] };
    const asked = [...new Set(split(s.text.replace("~1", "")))].filter((w) => !COMMON.has(w));
    const families = asked.map((w) => numbers(family(w)));
    const typed = asked.map((w) => numbers([w]));
    const has = (d: number, set: number[]) => set.some((n) => contains(words, d, n));
    const having = (d: number, sets: number[][]) => sets.filter((set) => has(d, set)).length;
    const inTitle = (d: number) => {
      const title = new Set(split(docs[d]?.title ?? ""));
      return asked.filter((w) => family(w).some((f) => title.has(f))).length;
    };
    const right = new Set(s.relevant);
    const at = found.findIndex((d) => right.has(d));
    const best = found[at] ?? s.relevant[0] ?? 0;
    const all = having(best, families);
    const exact = having(best, typed);
    const above = at < 0 ? found : found.slice(0, at);
    const [first] = above;
    if (first !== undefined) {
      count["not first"]++;
      count["fewer words above"] += Number(above.every((d) => having(d, families) < all));
      count["other form above"] += Number(above.every((d) => having(d, typed) < exact));
      count["as good above"] += Number(
        exact > 0 && typed.every((set) => has(first, set) || !has(best, set)),
      );
      count["title above"] += Number(inTitle(first) > inTitle(best));
    } else if (at === 0 && (scores[1] ?? 0) >= 0.95 * (scores[0] ?? 0)) {
      count["close second"]++;
    }
    const below = at < 0 ? [] : found.slice(at + 1);
    count["more words below"] += Number(
      below.some((d) => !right.has(d) && having(d, families) > all),
    );
  });
  return Object.fromEntries(Object.entries(count).map(([k, n]) => [k, n / searches.length]));
}

function score(
  c: Collection,
  kind: string,
  searches: Search[],
  ask: (s: Search, text: string) => Hits,
): Row {
  const hits = searches.map((s) => ask(s, s.text));
  if (hits.every((h) => h.docs.length === 0)) {
    throw new Error(`${c.name} ${kind}: no search returned anything`);
  }
  const rankIn = (h: Hits, d: number) => {
    const at = h.docs.indexOf(d);
    return at < 0 ? null : at + 1;
  };
  const key = (d: number) => c.docs[d]?.key ?? "";
  const unaltered = searches.flatMap((s) =>
    s.unaltered === undefined ? [] : [s.relevant.map((d) => rankIn(ask(s, s.unaltered ?? ""), d))],
  );
  const answers = searches.map((s, i): Answer => {
    const h = hits[i] ?? { docs: [], scores: [] };
    const before = unaltered[i]?.filter((r) => r !== null);
    return {
      search: s.text,
      ...(s.customer > 0 && { customer: FORUMS[s.customer - 1] }),
      ranks: Object.fromEntries(s.relevant.map((d) => [key(d), rankIn(h, d)])),
      ...(before && { unaltered: before.length > 0 ? Math.min(...before) : null }),
      first: h.docs.slice(0, 3).map(key),
    };
  });
  const row: Row = { collection: c.name, kind, measures: {}, causes: {}, answers };
  for (const m of MEASURES) {
    if (m !== "ndcg10" || kind === "judged") {
      row.measures[m] = interval(
        answers.map((a) => measure(m, Object.values(a.ranks))),
        `${c.name}/${kind}/${m}`,
      );
    }
  }
  if (unaltered.length > 0) {
    const values = unaltered.map((ranks) => measure("mrr10", ranks));
    row.unalteredMrr10 = values.reduce((a, b) => a + b, 0) / values.length;
  }
  row.causes = causes(c, searches, hits);
  return row;
}

function run(args: string[]): void {
  const started = performance.now();
  const lap = (what: string) =>
    console.error(`${((performance.now() - started) / 1000).toFixed(1).padStart(6)} s  ${what}`);
  const texts = textsFolder(args);
  const outAt = args.indexOf("--out");
  const out = outAt >= 0 ? args[outAt + 1] : path.join(texts, "results.json");
  if (!out) {
    throw new Error("--out needs a file");
  }
  const libPath = library();
  checkTexts(texts);
  const collections = readCollections(texts);
  lap("read the texts");

  const folder = fs.mkdtempSync(path.join(texts, "index-"));
  const asked = createHash("sha256");
  const rows: Row[] = [];
  try {
    for (const c of collections) {
      const kinds = makeSearches(c);
      asked.update(JSON.stringify([c.name, kinds]));
      lap(`${c.name}: made the searches`);
      const index = build(c, folder, libPath);
      checkLoaded(libPath);
      lap(`${c.name}: built the index of ${c.docs.length} documents`);
      const ask = (s: Search, text: string): Hits => {
        const filter = s.customer > 0 ? { tenant_id: s.customer } : {};
        const { hits } = index.search(text, { limit: DEPTH, filter });
        return { docs: hits.map((h) => h.id - 1), scores: hits.map((h) => h.score) };
      };
      for (const [kind, searches] of Object.entries(kinds)) {
        rows.push(score(c, kind, searches, ask));
      }
      index.close();
      lap(`${c.name}: scored`);
    }
  } finally {
    fs.rmSync(folder, { recursive: true, force: true });
  }

  const results: Results = {
    searches: asked.digest("hex"),
    library: {
      sha256: createHash("sha256").update(fs.readFileSync(libPath)).digest("hex"),
      version: TalonNativeIndex.version(libPath),
    },
    rows,
  };
  fs.writeFileSync(out, `${JSON.stringify(results)}\n`);
  console.log(`${results.library.version}, library ${results.library.sha256.slice(0, 12)}\n`);
  console.log(`${resultTable(results)}\n\n${causeTable(results)}\n\nwritten to ${out}`);
}

const [mode, before, after] = process.argv.slice(2);
if (mode === "compare") {
  if (!before || !after) {
    throw new Error("usage: bun bench/quality/run.ts compare <before.json> <after.json>");
  }
  const read = (file: string) => JSON.parse(fs.readFileSync(file, "utf8")) as Results;
  console.log(compareTable(read(before), read(after)));
} else {
  run(process.argv.slice(2));
}

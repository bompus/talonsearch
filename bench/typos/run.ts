// Asks engines the same searches, spelled right and misspelled. README.md explains the method.
//   bun bench/typos/run.ts [--texts <folder>] [--out <file>] [engine]...
// The results of an engine replace its older ones in the file, and those of the others stay.
import fs from "node:fs";
import path from "node:path";
import { localDate, runDirectory, stopProc } from "../compare/common.ts";
import { downloadAll, textsFolder } from "../quality/download.ts";
import { family } from "../quality/spelling.ts";
import { split, type Collection } from "../quality/texts.ts";
import { ENGINES, startEngine, type Engine, type Form } from "./engines.ts";
import { searchesFor, type Pair, type Searches } from "./searches.ts";
import { readCollections, readMisspellings, SOURCES } from "./texts.ts";

/** Shares are from 0 to 1. */
export interface PairScore {
  searches: number;
  /** A right document is in the first ten, for the search as it was meant and as it was typed. */
  meant: number;
  typed: number;
}

/** With the engine's handling of typos on or off. */
export interface Scores {
  words: Partial<Record<Form, PairScore>>;
  questions?: Partial<Record<Form, PairScore>>;
  /** nDCG@10 of questions without a mistake. */
  correct?: { searches: number; ndcg: number };
  /** The first document has the word that was meant, or it has not, or there is none. */
  alone: { searches: number; right: number; wrong: number };
  unknown: { searches: number; answered: number };
}

export interface Results {
  documents: Record<string, number>;
  engines: Record<
    string,
    { version: string; date: string; collections: Record<string, { on: Scores; off: Scores }> }
  >;
}

/** Eight at a time, answers in the order of `items`. */
async function each<T, U>(items: T[], ask: (item: T) => Promise<U>): Promise<U[]> {
  const out: U[] = [];
  const waiting = items.entries();
  await Promise.all(
    Array.from({ length: 8 }, async () => {
      for (const [i, item] of waiting) {
        out[i] = await ask(item);
      }
    }),
  );
  return out;
}

const share = (list: boolean[]) => list.filter(Boolean).length / list.length;

function ndcg(ids: number[], right: Set<number>): number {
  const gain = (i: number) => 1 / Math.log2(i + 2);
  const got = ids.reduce((sum, id, i) => sum + (right.has(id) ? gain(i) : 0), 0);
  return got / Array.from({ length: Math.min(10, right.size) }, (_, i) => gain(i)).reduce(sum2);
}
const sum2 = (a: number, b: number) => a + b;

async function score(e: Engine, c: Collection, s: Searches, typos: boolean): Promise<Scores> {
  const ask = async (text: string, customer: number, form: Form) =>
    (await e.ask({ collection: c.name, text, customer, form, typos })).map((id) => id - 1);
  const pairs = async (list: Pair[]) => {
    const forms: Partial<Record<Form, PairScore>> = {};
    for (const form of e.forms) {
      const found = async (text: string, p: Pair) =>
        (await ask(text, p.customer, form)).some((d) => p.relevant.includes(d));
      const meant = await each(list, (p) => found(p.meant, p));
      const typed = await each(list, (p) => found(p.typed, p));
      forms[form] = { searches: list.length, meant: share(meant), typed: share(typed) };
    }
    return forms;
  };
  const form = e.forms[0]!;
  const alone = await each(s.alone, async ({ typed, meant }) => {
    const [first] = await ask(typed, 0, form);
    if (first === undefined) {
      return "none";
    }
    const text = new Set(split(`${c.docs[first]?.title}\n${c.docs[first]?.body}`));
    return family(meant).some((w) => text.has(w)) ? "right" : "wrong";
  });
  const unknown = await each(s.unknown, async (w) => (await ask(w, 0, form)).length > 0);
  const correct = await each(s.correct, async (q) =>
    ndcg(await ask(q.text, q.customer, form), new Set(q.relevant)),
  );
  return {
    words: await pairs(s.words),
    ...(s.questions.length > 0 && { questions: await pairs(s.questions) }),
    ...(correct.length > 0 && {
      correct: { searches: correct.length, ndcg: correct.reduce(sum2) / correct.length },
    }),
    alone: {
      searches: alone.length,
      right: share(alone.map((a) => a === "right")),
      wrong: share(alone.map((a) => a === "wrong")),
    },
    unknown: { searches: unknown.length, answered: share(unknown) },
  };
}

function writeDocuments(c: Collection, file: string): void {
  const rows = c.docs.map((doc, d) =>
    JSON.stringify({
      id: d + 1,
      title: doc.title,
      body: doc.body,
      ...(doc.customer > 0 && { tenant_id: doc.customer }),
    }),
  );
  fs.writeFileSync(file, `${rows.join("\n")}\n`);
}

if (import.meta.main) {
  const args = process.argv.slice(2);
  const texts = textsFolder(args);
  const at = args.indexOf("--out");
  const out = path.resolve(at >= 0 ? (args[at + 1] ?? "") : path.join(texts, "../typos.json"));
  const names = args.filter((a, i) => !a.startsWith("--") && !args[i - 1]?.startsWith("--"));
  const unknown = names.find((n) => !(n in ENGINES));
  if (unknown) {
    throw new Error(`there is no engine ${unknown}; use ${Object.keys(ENGINES).join(", ")}`);
  }
  await downloadAll(texts, SOURCES);
  const misspelled = readMisspellings(texts);
  const collections = readCollections(texts).map((c) => ({ c, s: searchesFor(c, misspelled) }));
  const results: Results = fs.existsSync(out)
    ? (JSON.parse(fs.readFileSync(out, "utf8")) as Results)
    : { documents: {}, engines: {} };
  const files = runDirectory("typos-documents");
  for (const { c, s } of collections) {
    writeDocuments(c, path.join(files, `${c.name}.jsonl`));
    results.documents[c.name] = c.docs.length;
    const counts = Object.entries(s).map(([kind, list]) => `${list.length} ${kind}`);
    console.log(`${c.name}: ${c.docs.length} documents, ${counts.join(", ")}`);
  }
  for (const name of names.length > 0 ? names : Object.keys(ENGINES)) {
    const started = Date.now();
    const engine = await startEngine(name, runDirectory(`typos-${name}`));
    try {
      const scores: Record<string, { on: Scores; off: Scores }> = {};
      for (const { c, s } of collections) {
        const held = await engine.load(c.name, path.join(files, `${c.name}.jsonl`));
        if (held !== c.docs.length) {
          throw new Error(`${name} holds ${held} documents, not ${c.docs.length}`);
        }
        await engine.setTypos?.(c.name, true);
        const on = await score(engine, c, s, true);
        await engine.setTypos?.(c.name, false);
        scores[c.name] = { on, off: await score(engine, c, s, false) };
      }
      const { version } = engine;
      results.engines[name] = { version, date: localDate(), collections: scores };
      fs.writeFileSync(out, `${JSON.stringify(results, undefined, 2)}\n`);
      console.log(`${name} ${version}: ${Math.round((Date.now() - started) / 1000)} s`);
    } finally {
      if (engine.server) {
        await stopProc(engine.server, 15_000);
      }
    }
  }
  console.log(`results are in ${out}`);
  process.exit(0);
}

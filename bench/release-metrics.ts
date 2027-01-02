// Measures this version and the last release in turns, and saves every run: the time of what users do, memory, the size
// of what they download and store, and how long a build takes. A release is checked with the file, and anything that got
// worse needs the maintainer's approval. Instruction counts (bench/count.ts) can fall while the time of a search goes up.
// Needs Linux, and a checkout of the last release. Run `bun run build:native && bun run build:wasm` in both.
// Usage: bun bench/release-metrics.ts <that checkout> --previous v<version> [--rounds 10] [--builds 1] [--record]
// Takes about two minutes on a quiet machine, and eight for each round of builds. `--record` adds the runs to those of
// this commit that the file has: a build that is more than 10% slower needs two more, `--rounds 0 --builds 2`. Delete
// the file to start again, as after runs that other work disturbed. Both sides use this version's client.
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { parseArgs } from "node:util";
import { brotliCompressSync } from "node:zlib";
import { TalonNativeIndex } from "../packages/talonsearch/src/native-bun.ts";
import { builtLibrary } from "../native/bun-zstd/build.ts";
import { assertCleanReleaseInputs, verifyRecordLibraries } from "../scripts/check-last-release.ts";
import { CORPUS_FIELDS, FILTERS, generateProtocolV2Corpus, PLAIN_FIELDS } from "./corpus.ts";
import { readBuildInfo } from "./count.ts";
import { dirSizeBytes, measureP50 } from "./measure.ts";

const DOCS = 200_000;
const THREADS = Math.min(12, os.availableParallelism());
/** Documents for each of the writes, and how often each write is repeated in a round: together less than the fifth of
 * an index from which on it is rewritten in the background. */
const WRITTEN = 10_000;
const WRITES = 3;
const root = path.resolve(import.meta.dir, "..");
const LIBRARY = "target/release/libtalonsearch_ffi.so";

type Kind = "time" | "memory" | "size" | "build" | "rebuild";
/** The values of one run, by kind and name. */
type Run = Partial<Record<Kind, Record<string, number>>>;
const UNITS: Record<Kind, string> = {
  time: "ms",
  memory: "MiB",
  size: "KiB",
  build: "s",
  rebuild: "s",
};

/** The most memory that this process has had, in MiB. */
function mostMemory(): number {
  const status = fs.readFileSync("/proc/self/status", "utf8");
  return Number(/^VmHWM:\s+(\d+) kB$/m.exec(status)![1]) / 1024;
}

/** Each operation with one library, in a process of its own. */
function measureAll(dir: string): Run {
  const ms: Record<string, number> = {};
  const memory: Record<string, number> = {};
  const once = <T>(work: () => T): [number, T] => {
    const start = performance.now();
    const result = work();
    return [performance.now() - start, result];
  };
  const middle = (times: number[]) => times.sort((a, b) => a - b)[times.length >> 1]!;
  const place = fs.mkdtempSync(path.join(dir, "index-"));
  const [build, built] = once(() =>
    TalonNativeIndex.buildAndOpen(path.join(dir, "corpus.jsonl"), path.join(place, "corpus"), {
      schema: { fields: CORPUS_FIELDS },
      threads: THREADS,
    }),
  );
  ms["index 200,000 documents"] = build;
  memory["most while indexing 200,000 documents"] = mostMemory();
  const size = { "index of 200,000 documents": dirSizeBytes(path.join(place, "corpus")) / 1024 };
  built.close();
  ms["open"] = middle(
    Array.from({ length: 20 }, () => {
      const [open, index] = once(() => TalonNativeIndex.open(path.join(place, "corpus")));
      index.close();
      return open;
    }),
  );
  const index = TalonNativeIndex.open(path.join(place, "corpus"));
  const plain = TalonNativeIndex.buildAndOpen(
    path.join(dir, "plain.jsonl"),
    path.join(place, "plain"),
    { schema: { fields: PLAIN_FIELDS }, threads: THREADS },
  );
  const time = (name: string, runs: number, call: () => unknown) => {
    ms[name] = measureP50(call, runs / 4, runs);
  };
  time("one word", 10_000, () => index.search("overtime"));
  time("rare word", 10_000, () => index.search("subpoena"));
  time("two words", 10_000, () => index.search("registered nurse"));
  time("either of two words", 10_000, () => index.search("family | leave"));
  time("phrase", 10_000, () => index.search('"paid family leave"'));
  time("part of a word", 10_000, () => index.search("@(title,code) *ueen*"));
  time("typo", 10_000, () => index.search("reimbursment~1"));
  time("as you type", 5000, () => index.complete("annual le"));
  time("newest first", 5000, () => index.search("overtime", { sort: ["-year", "id"] }));
  time("page 50", 4000, () => index.search("overtime", { offset: 980, limit: 20 }));
  time("with documents", 5000, () => index.search("overtime", { include_docs: true }));
  time("with highlights", 4000, () => index.search("registered nurse", { highlight: true }));
  time("facets", 2000, () => index.search("overtime", { facets: ["status", "year"] }));
  time("all matching IDs", 200, () => index.searchIds("handbook"));
  time("20 customers", 500, () => {
    for (const filter of FILTERS.customer) {
      index.search("handbook", { filter });
    }
  });
  time("3 statuses", 2000, () => {
    for (const filter of FILTERS.status) {
      plain.search("handbook", { filter });
    }
  });
  time("5 years", 1000, () => {
    for (const filter of FILTERS.year) {
      plain.search("handbook", { filter });
    }
  });
  let next = 0;
  time("one document by ID", 10_000, () => index.getDoc(1 + ((next += 7919) % DOCS)));
  const sample = index.getDoc(1)!;
  let written = 0;
  time("write one, find it", 1000, () => {
    written++;
    index.upsert({ ...sample, title: `fresh${written}` });
    if (index.search(`fresh${written}`).hits.length !== 1) {
      throw new Error("a document that was written is not found");
    }
  });
  const replaced: number[] = [];
  const deleted: number[] = [];
  for (let i = 0; i < WRITES; i++) {
    const ids = Array.from({ length: WRITTEN }, (_, at) => 1 + i * WRITTEN + at);
    const docs = index.getDocs(ids).filter((doc) => doc !== null);
    replaced.push(once(() => index.upsert(docs))[0]);
    index.persist();
    const [took, count] = once(() => index.delete(ids));
    if (count !== WRITTEN) {
      throw new Error(`deleted ${count} documents of ${WRITTEN}`);
    }
    deleted.push(took);
    index.persist();
  }
  ms["replace 10,000"] = middle(replaced);
  ms["delete 10,000"] = middle(deleted);
  ms["merge all"] = once(() => index.compact(THREADS))[0];
  // With the background work that this starts.
  const half = Array.from({ length: 10 }, (_, batch) => {
    const first = WRITES * WRITTEN + batch * WRITTEN + 1;
    const docs = index.getDocs(Array.from({ length: WRITTEN }, (_, at) => first + at));
    return docs.filter((doc) => doc !== null);
  });
  ms["replace 100,000 in tens, merge all"] = once(() => {
    for (const docs of half) {
      index.upsert(docs);
    }
    index.compact(THREADS);
  })[0];
  index.close();
  plain.close();
  memory["most, all operations"] = mostMemory();
  fs.rmSync(place, { recursive: true });
  return { time: ms, memory, size };
}

/** The most memory of a process that opens the index and searches. */
function measureSearches(dir: string): Run {
  const index = TalonNativeIndex.open(path.join(dir, "searched"));
  for (let i = 0; i < 20_000; i++) {
    index.search(i % 2 ? "registered nurse" : "overtime", { include_docs: true });
  }
  index.close();
  return { memory: { "most while searching": mostMemory() } };
}

/** What users download and install, in KiB. */
function sizesOf(tree: string): Run {
  const size: Record<string, number> = {};
  for (const [name, file] of Object.entries({
    library: LIBRARY,
    "command talonsearch": "target/release/talonsearch",
    "server talonsearchd": "target/release/talonsearchd",
  })) {
    const bytes = fs.readFileSync(path.join(tree, file));
    size[name] = bytes.length / 1024;
    size[`${name}, compressed`] = brotliCompressSync(bytes, { params: { 1: 5 } }).length / 1024;
  }
  // A version with engines for English alone gives those to a page that names no other language.
  for (const [name, engine] of [
    ["browser engine, English", "talonsearch"],
    ["browser engine for a bundle, English", "talonsearch-bundle"],
    ["browser engine, all languages", null],
  ] as const) {
    const dist = path.join(tree, "packages/talonsearch/dist");
    const files = engine ? [`${engine}-en.wasm`, "talonsearch.wasm"] : ["talonsearch.wasm"];
    const file = files.map((one) => path.join(dist, one)).find((one) => fs.existsSync(one));
    if (!file) {
      throw new Error(`${dist} has no engine: run \`bun run build:wasm\` there`);
    }
    size[`${name}, compressed`] = brotliCompressSync(fs.readFileSync(file)).length / 1024;
  }
  return { size };
}

/** Seconds of a build of everything that is native, from nothing and after a change to one file. */
function buildsOf(tree: string, dir: string): Run {
  const target = fs.mkdtempSync(path.join(dir, "target-"));
  const env = { ...process.env, CARGO_TARGET_DIR: target, TALONSEARCH_BUN_ZSTD: builtLibrary() };
  const packages = ["talonsearch-ffi", "talonsearchd", "talonsearch-cli"];
  const build = (): number => {
    const start = performance.now();
    const child = spawnSync(
      "cargo",
      ["build", "--release", "--locked", "--quiet", ...packages.flatMap((name) => ["-p", name])],
      { cwd: tree, encoding: "utf8", env },
    );
    if (child.status !== 0) {
      throw new Error(`${tree}: ${child.error ?? child.stderr}`);
    }
    return (performance.now() - start) / 1000;
  };
  try {
    const clean = build();
    const file = path.join(tree, "crates/talonsearch-core/src/lib.rs");
    const { atime, mtime } = fs.statSync(file);
    try {
      fs.utimesSync(file, new Date(), new Date());
      return {
        build: { "release build": clean },
        rebuild: { "release build after a change to the core": build() },
      };
    } finally {
      fs.utimesSync(file, atime, mtime);
    }
  } finally {
    fs.rmSync(target, { recursive: true, force: true });
  }
}

/** One row for each name, with the values of both sides in the order of the rounds. */
function rowsOf(before: Run[], after: Run[]) {
  const all = (runs: Run[], kind: Kind, name: string) =>
    runs.map((run) => run[kind]?.[name]).filter((value) => value !== undefined);
  return (Object.keys(UNITS) as Kind[]).flatMap((kind) => {
    const names = new Set(after.flatMap((run) => Object.keys(run[kind] ?? {})));
    return [...names].map((name) => ({
      name,
      kind,
      unit: UNITS[kind],
      better: "lower",
      before: all(before, kind, name).map((value) => Number(value.toPrecision(5))),
      after: all(after, kind, name).map((value) => Number(value.toPrecision(5))),
    }));
  });
}

interface Options {
  older: string;
  previous: string;
  rounds: number;
  builds: number;
  isRecorded: boolean;
}

function main({ older, previous, rounds, builds, isRecorded }: Options): void {
  const trees = [path.resolve(older), root];
  const infos = trees.map((tree) => readBuildInfo(path.join(tree, LIBRARY)));
  if (infos[0]!.zstd !== infos[1]!.zstd) {
    throw new Error("the libraries use a different zstd: run `bun run build:native` in both");
  }
  const head = spawnSync("git", ["rev-parse", "HEAD"], { cwd: root, encoding: "utf8" });
  const commit = head.stdout.trim();
  if (isRecorded) {
    const { previousTag } = verifyRecordLibraries(root, infos[1]!, infos[0]);
    if (previous !== previousTag) {
      throw new Error(`the last release is ${previousTag}`);
    }
  }
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "metrics-"));
  const runs: [Run[], Run[]] = [[], []];
  /** Each goes first in turn, so that neither always has the warmer machine. */
  const inTurns = (times: number, measure: (tree: string) => Run) => {
    for (let round = 0; round < times; round++) {
      for (const side of round % 2 ? [1, 0] : [0, 1]) {
        runs[side]!.push(measure(trees[side]!));
      }
    }
  };
  const inProcess = (tree: string, what: string): Run => {
    const child = spawnSync(process.execPath, [import.meta.path, what, dir], {
      encoding: "utf8",
      env: { ...process.env, TALONSEARCH_LIB_PATH: path.join(tree, LIBRARY) },
    });
    if (child.status !== 0) {
      throw new Error(`${tree}: ${child.error ?? child.stderr}`);
    }
    return JSON.parse(child.stdout);
  };
  try {
    if (rounds > 0) {
      inTurns(1, sizesOf);
      generateProtocolV2Corpus(path.join(dir, "corpus.jsonl"), DOCS);
      generateProtocolV2Corpus(path.join(dir, "plain.jsonl"), DOCS, { hasCustomer: false });
    }
    inTurns(rounds, (tree) => inProcess(tree, "--all"));
    inTurns(rounds, (tree) => {
      inProcess(tree, "--index");
      const run = inProcess(tree, "--searches");
      fs.rmSync(path.join(dir, "searched"), { recursive: true });
      return run;
    });
    inTurns(builds, (tree) => buildsOf(tree, dir));
    const rows = rowsOf(...runs);
    const file = path.join(root, "bench/results/release-metrics.json");
    const saved =
      isRecorded && fs.existsSync(file) ? JSON.parse(fs.readFileSync(file, "utf8")) : null;
    if (saved?.previous === previous && saved.commit === commit) {
      for (const old of saved.rows as typeof rows) {
        const row = rows.find(({ kind, name }) => kind === old.kind && name === old.name);
        if (!row) {
          rows.push(old);
        } else if (row.kind !== "size") {
          row.before.unshift(...old.before);
          row.after.unshift(...old.after);
        }
      }
      const kinds = Object.keys(UNITS);
      rows.sort((a, b) => kinds.indexOf(a.kind) - kinds.indexOf(b.kind));
    }
    const middle = (values: number[]) => values.toSorted((a, b) => a - b)[values.length >> 1]!;
    console.log(`Metric\t${previous}\tthis version\tchange`);
    for (const { name, unit, before, after } of rows) {
      const [old, now] = [middle(before), middle(after)];
      const change = ((now / old - 1) * 100).toFixed(1);
      console.log(`${name}\t${old} ${unit}\t${now} ${unit}\t${change}%`);
    }
    if (isRecorded) {
      assertCleanReleaseInputs(root);
      fs.writeFileSync(file, `${JSON.stringify({ previous, commit, rows }, null, 2)}\n`);
    }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

const args = process.argv.slice(2);
if (args[0] === "--all") {
  console.log(JSON.stringify(measureAll(args[1]!)));
} else if (args[0] === "--index") {
  const schema = { fields: CORPUS_FIELDS };
  const [from, to] = ["corpus.jsonl", "searched"].map((name) => path.join(args[1]!, name));
  TalonNativeIndex.buildAndOpen(from!, to!, { schema, threads: THREADS }).close();
  console.log("{}");
} else if (args[0] === "--searches") {
  console.log(JSON.stringify(measureSearches(args[1]!)));
} else {
  const { values, positionals } = parseArgs({
    args,
    allowPositionals: true,
    options: {
      previous: { type: "string" },
      rounds: { type: "string", default: "10" },
      builds: { type: "string", default: "1" },
      record: { type: "boolean", default: false },
    },
  });
  const [older] = positionals;
  if (
    !older ||
    !/^v\d/.test(values.previous ?? "") ||
    !/^\d+ \d+$/.test(`${values.rounds} ${values.builds}`)
  ) {
    console.error(
      "usage: bun bench/release-metrics.ts <checkout of the last release> --previous v<version> [--rounds 10] [--builds 1] [--record]",
    );
    process.exit(2);
  }
  main({
    older,
    previous: values.previous!,
    rounds: Number(values.rounds),
    builds: Number(values.builds),
    isRecorded: values.record,
  });
}

// Counts the processor instructions of usual searches, a write and a merge with this library and with an older one, to
// see added work before a timed run could show it. Needs no quiet machine. It does not replace a measurement of time,
// because some instructions take much longer than others. Everything goes through JSON, as from the Go, PHP and Python
// clients. Then compares the most memory of imports, a merge and searches. Needs Linux and a C library built with
// `bun run build:native` for each side.
// Usage: bun bench/count.ts <older libtalonsearch_ffi.so> [--limit <percent, 0.5 unless given>] [--record[=<file>]]
//        [--lib <this libtalonsearch_ffi.so>] [--no-build] [--allow-zstd-mismatch] [--accepted <file> --base-ref <ref>]
// Exits 1 when a row of instructions grew by more than the limit, one of memory by more than its own, or the
// fixed corpus index grew by more than the disk limit.
import { cc, CString, dlopen, type Pointer } from "bun:ffi";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import {
  CORPUS_FIELDS,
  FILTERS,
  generateProtocolV2Corpus,
  PLAIN_FIELDS,
  type Filter,
} from "./corpus.ts";
import { dirSizeBytes, ensureReleaseNative } from "./measure.ts";
import {
  assertCleanReleaseInputs,
  COUNT_LIMIT_PERCENT,
  DISK_LIMIT_PERCENT,
  DISK_ROWS,
  INSTRUCTION_ROWS,
  MEMORY_ROWS,
  recordLastReleaseSection,
  usesMoreMemory,
  verifyRecordLibraries,
  type BuildIdentity,
  type CountRow,
  type ReleaseInputs,
} from "../scripts/check-last-release.ts";
import { hasOwnTemp, runInOwnTemp } from "../scripts/own-temp.ts";

const DOCS = 100_000;
const WRITTEN = 5_000;
// Small segments beside the large one, and documents still in memory, so that work for each of them shows.
const SEGMENTS = 5;
const SMALL = 500;
const ROUNDS = 3;
const THREADS = 4;
const MEMORY_ROUNDS = 5;
const MORE_ROUNDS = 10;
const OWN_DOCS = 300_000;
const LINES_OF_ONE_ID = 3_000_000;
const OWN_FIELDS = {
  fields: { name: "title", brand: "filter", price: "number", in_stock: "filter" },
};
const OWN_FIELDS_BEFORE_LIST = {
  fields: { title: "name" },
  filters: { brand: "text", price: "number", in_stock: "boolean" },
};
const ownLibrary = path.resolve(import.meta.dir, "../target/release/libtalonsearch_ffi.so");

type Search = { q: string; filter?: Filter; sort?: string[] };
const SEARCHES: Record<string, Search & Record<string, unknown>> = {
  "one word": { q: "overtime" },
  "one rare word": { q: "subpoena" },
  "two words": { q: "registered nurse" },
  "either of two words": { q: "family | leave" },
  phrase: { q: '"paid family leave"' },
  "part of a word": { q: "@(title,code) *ueen*" },
  typo: { q: "reimbursment~1" },
  "newest first": { q: "overtime", sort: ["-year", "id"] },
  "with documents": { q: "overtime", include_docs: true },
  "with highlights": { q: "registered nurse", highlight: true },
};

const withFilter = (filter: Filter): Search => ({ q: "handbook", filter });
/** Each is the mean of its searches, and the one with the most work. The last three are in an index of documents
 * without a customer. */
const FILTER_ROWS: Record<string, Search[]> = {
  "customer filter": FILTERS.customer.map(withFilter),
  status: FILTERS.status.map(withFilter),
  "status and year": FILTERS.status_and_year.map(withFilter),
  year: FILTERS.year.map(withFilter),
};

function beforeList({ q, filter, sort, ...others }: Search): object {
  const { year, ...builtIn } = filter ?? {};
  return {
    op: "search_parsed",
    query: q,
    filter: { ...builtIn, ...(year && { year_min: year.min }) },
    ...(sort && { sort_by: "year_desc" }),
    ...others,
  };
}

// Counts around the calls only: what JavaScript does differs from run to run.
const COUNTER = `
#include <stddef.h>
#include <stdint.h>
long syscall(long number, ...);
long read(int fd, void *to, size_t bytes);
static int counter;

/* Of this thread and of those that it starts from now on, outside of the kernel. 0 when it cannot. */
int start(void) {
  uint32_t event[32] = {0};
  event[1] = 128;                       /* the size of this list */
  event[2] = 1;                         /* PERF_COUNT_HW_INSTRUCTIONS */
  /* inherit, pinned, exclude_kernel, exclude_hv. Without the second, the system can take turns with others who
     count, and a call would seem to need less than it does. */
  event[10] = 1 << 1 | 1 << 2 | 1 << 5 | 1 << 6;
#ifdef __aarch64__
  counter = syscall(241, event, 0, -1, -1, 0);
#else
  counter = syscall(298, event, 0, -1, -1, 0);
#endif
  return counter > 0;
}

/* The least instructions of one of \`times\` calls, and the answer of the last one. 0 when it was not counted all the
   time: then a read gives nothing. */
double least(char *(*exec)(void *, const char *), void (*release)(char *), void *index, const char *command,
             int times, char **answer) {
  uint64_t before, after, least = UINT64_MAX;
  int is_whole = 1;
  while (times--) {
    is_whole &= read(counter, &before, 8) == 8;
    *answer = exec(index, command);
    is_whole &= read(counter, &after, 8) == 8;
    if (after - before < least) least = after - before;
    if (times) release(*answer);
  }
  return is_whole ? least : 0;
}
`;

/** The address of a function of a library, which the types of Bun do not name. */
const address = (of: unknown) => (of as { ptr: Pointer }).ptr;
const text = (value: string) => Buffer.from(`${value}\0`);

function load(library: string) {
  return dlopen(library, {
    talon_build_info: { args: [], returns: "ptr" },
    talon_build_and_open: { args: ["ptr", "ptr", "ptr", "u32"], returns: "ptr" },
    talon_open: { args: ["ptr"], returns: "ptr" },
    talon_exec_json: { args: ["ptr", "ptr"], returns: "ptr" },
    talon_free_str: { args: ["ptr"], returns: "void" },
  }).symbols;
}

export function readBuildInfo(library: string): BuildIdentity {
  const ptr = load(library).talon_build_info() as Pointer | null;
  if (!ptr) {
    throw new Error(`${library}: talon_build_info() returned null`);
  }
  return JSON.parse(new CString(ptr).toString()) as BuildIdentity;
}

function check(command: object, answer: Pointer | null): void {
  const said = answer ? new CString(answer).toString() : "no answer";
  if (!said.startsWith('{"ok":true')) {
    throw new Error(`${JSON.stringify(command).slice(0, 200)}: ${said}`);
  }
}

type Library = ReturnType<typeof load>;

/** Builds an index. A library from before the list of fields has those of the corpus built in, and other names for
 * what a search asks. */
function build(
  talon: Library,
  file: Buffer,
  place: Buffer,
  threads: number,
  settings: object | null,
  before: object | null,
): { index: Pointer | null; isBeforeList: boolean } {
  const as = (form: object | null) => {
    const json = form && text(JSON.stringify(form));
    return talon.talon_build_and_open(file, place, json, threads) as Pointer | null;
  };
  const index = as(settings);
  return index || !settings
    ? { index, isBeforeList: false }
    : { index: as(before), isBeforeList: true };
}

/** The instructions of every row with one library, in a process of its own on one core, so with one thread,
 * plus the size in MB of the fixed corpus index right after it is built. */
function countAll(
  library: string,
  dir: string,
): { counts: Record<string, number>; diskMB: number } {
  const source = path.join(dir, "counter.c");
  fs.writeFileSync(source, COUNTER);
  const { symbols: own } = cc({
    source,
    symbols: {
      start: { args: [], returns: "int" },
      least: { args: ["ptr", "ptr", "ptr", "ptr", "int", "ptr"], returns: "double" },
    },
  });
  if (!own.start()) {
    throw new Error("this system does not let a program count its own instructions");
  }
  const talon = load(library);
  const indexOf = (file: string, fields: object) => {
    const [corpus, place] = [`${file}.jsonl`, `index/${file}`].map((at) =>
      text(path.join(dir, at)),
    );
    const { index, isBeforeList } = build(talon, corpus!, place!, 1, { fields }, null);
    if (!index) {
      throw new Error(`${library} cannot build an index`);
    }
    return { index, isBeforeList };
  };
  const { index, isBeforeList } = indexOf("corpus", CORPUS_FIELDS);
  const diskMB = Number((dirSizeBytes(path.join(dir, "index", "corpus")) / 1048576).toFixed(2));
  const { index: plain } = indexOf("plain", PLAIN_FIELDS);
  const count = (command: object, times: number, index: Pointer): number => {
    const answer = new BigUint64Array(1);
    const [exec, release] = [address(talon.talon_exec_json), address(talon.talon_free_str)];
    const least = own.least(exec, release, index, text(JSON.stringify(command)), times, answer);
    if (least === 0) {
      throw new Error(
        "another program uses the counters of this processor; try again when it is done",
      );
    }
    check(command, Number(answer[0]) as Pointer);
    return least;
  };
  const docs: object[] = JSON.parse(fs.readFileSync(path.join(dir, "more.json"), "utf8"));
  for (let i = 0; i <= SEGMENTS; i++) {
    count({ op: "upsert", docs: docs.splice(0, SMALL) }, 1, index);
    if (i < SEGMENTS) {
      count({ op: "flush_l0", threads: 1 }, 1, index);
    }
  }
  const counts: Record<string, number> = {};
  const command = (search: Search) =>
    isBeforeList ? beforeList(search) : { op: "search", ...search };
  for (const [name, search] of Object.entries(SEARCHES)) {
    counts[name] = count(command(search), 300, index);
  }
  for (const [name, searches] of Object.entries(FILTER_ROWS)) {
    const from = searches[0]!.filter!.tenant_id ? index : plain;
    const each = searches.map((search) => count(command(search), 30, from));
    counts[name] = each.reduce((a, b) => a + b) / each.length;
    counts[`${name}, most`] = Math.max(...each);
  }
  counts["write"] = count({ op: "upsert", docs }, 1, index);
  counts["merge"] = count({ op: "compact" }, 1, index);
  return { counts, diskMB };
}

/** The file of each row that imports one. */
const IMPORTS: Record<string, string> = {
  import: "corpus",
  "own fields": "own",
  "one ID": "one",
  "one ID, own": "one",
};

/** Does the work of one row of memory, or prepares the index of the last two. */
function work(row: string, library: string, dir: string): void {
  const talon = load(library);
  const place = text(path.join(dir, "index"));
  const file = row === "prepare" ? "corpus" : IMPORTS[row];
  const forms: [object | null, object | null] = row.includes("own")
    ? [OWN_FIELDS, OWN_FIELDS_BEFORE_LIST]
    : [file === "corpus" ? { fields: CORPUS_FIELDS } : null, null];
  const index = file
    ? build(talon, text(path.join(dir, `${file}.jsonl`)), place, THREADS, ...forms).index
    : talon.talon_open(place);
  if (!index) {
    throw new Error(`${library} cannot ${file ? "build" : "open"} an index`);
  }
  const exec = (command: object) => {
    const answer = talon.talon_exec_json(index, text(JSON.stringify(command))) as Pointer | null;
    check(command, answer);
    talon.talon_free_str(answer);
  };
  if (row === "prepare") {
    const docs: object[] = JSON.parse(fs.readFileSync(path.join(dir, "more.json"), "utf8"));
    for (let i = 0; i < SEGMENTS; i++) {
      exec({ op: "upsert", docs: docs.splice(0, SMALL) });
      exec({ op: "flush_l0", threads: THREADS });
    }
    exec({ op: "upsert", docs: docs.splice(0, SMALL) });
  } else if (row === "searches") {
    const settings = fs.readFileSync(path.join(dir, "index/schema.json"), "utf8");
    const isBeforeList = !settings.includes('"customer"');
    for (let i = 0; i < 20; i++) {
      for (const search of [...Object.values(SEARCHES), FILTER_ROWS["customer filter"]![i]!]) {
        exec(isBeforeList ? beforeList(search) : { op: "search", ...search });
      }
    }
  } else if (row === "merge of all") {
    exec({ op: "compact", threads: THREADS });
  }
}

/** The most memory that this process has had, in MiB. */
function mostMemory(): number {
  const status = fs.readFileSync("/proc/self/status", "utf8");
  return Number(/^VmHWM:\s+(\d+) kB$/m.exec(status)![1]) / 1024;
}

/** Runs this script for one library in a process of its own, and returns what it prints. */
function runOne<T>(before: string[], ...args: string[]): T {
  const [program, ...rest] = [...before, process.execPath, import.meta.path, ...args];
  const run = spawnSync(program!, rest, { encoding: "utf8" });
  if (run.status !== 0) {
    throw new Error(`${args.join(" ")}: ${run.error ?? run.stderr}`);
  }
  return JSON.parse(run.stdout);
}

type Counts = Record<string, number>;

/** The value that a quarter of the rounds pass. The least and the middle say too little on a busy processor, where
 * threads wait and less is in memory at once, and the highest one is there by chance. */
function upperQuarter(rounds: number[]): number {
  return rounds.toSorted((a, b) => a - b)[Math.round((rounds.length - 1) * 0.75)]!;
}

/** Numerically stable strict `>` check for a percent ceiling so exact boundaries do not fail on FP rounding. */
export function isOverPercent(before: number, after: number, limitPercent: number): boolean {
  const scaledDelta = (after - before) * 100;
  const scaledLimit = before * limitPercent;
  const tol = 1e-12 * Math.max(1, Math.abs(before) * 100, Math.abs(scaledLimit));
  return scaledDelta > scaledLimit + tol;
}

/** Row-aware memory ceiling check shared by confirmation rounds and the final verdict. */
export function isOverMemory(
  before: number,
  after: number,
  row: string,
  accepted?: AcceptedLimits,
): boolean {
  const pct = accepted?.memory[row];
  if (pct !== undefined) {
    return isOverPercent(before, after, pct) && after > before + 4;
  }
  return usesMoreMemory(before, after);
}

/** Row-aware disk ceiling check: an accepted percent, else the fixed disk limit. */
export function isOverDisk(
  before: number,
  after: number,
  row: string,
  accepted?: AcceptedLimits,
): boolean {
  return isOverPercent(before, after, accepted?.disk[row] ?? DISK_LIMIT_PERCENT);
}

/** The most memory of each row with each library. The libraries take turns, so that others disturb both. */
function memoryOf(
  libraries: readonly string[],
  tmp: string,
  isOver: (before: number, after: number, row: string) => boolean,
): Counts[] {
  const index = path.join(tmp, "index");
  // Not all work of an import is in the threads that it is told to use.
  const withThreads = ["env", `RAYON_NUM_THREADS=${THREADS}`];
  const parts = (side: number) => path.join(tmp, `parts_${side}`);
  for (const [side, library] of libraries.entries()) {
    runOne(withThreads, "--memory", library, tmp, "prepare");
    fs.renameSync(index, parts(side));
  }
  const [then, now]: [Counts, Counts] = [{}, {}];
  for (const row of MEMORY_ROWS) {
    const all: [number[], number[]] = [[], []];
    const measure = (rounds: number) => {
      for (let i = 0; i < rounds * 2; i++) {
        const side = i % 2;
        if (!(row in IMPORTS)) {
          fs.cpSync(parts(side), index, { recursive: true });
        }
        all[side]!.push(runOne<number>(withThreads, "--memory", libraries[side]!, tmp, row));
        fs.rmSync(index, { recursive: true });
      }
      then[row] = upperQuarter(all[0]);
      now[row] = upperQuarter(all[1]);
      return isOver(then[row], now[row], row);
    };
    // What is there by chance goes away with more rounds.
    if (measure(MEMORY_ROUNDS)) {
      measure(MORE_ROUNDS);
    }
  }
  return [then, now];
}

export interface AcceptedLimits {
  instructions: Record<string, number>;
  memory: Record<string, number>;
  disk: Record<string, number>;
}

const KNOWN_INSTRUCTION_ROWS = new Set<string>(INSTRUCTION_ROWS);
const KNOWN_MEMORY_ROWS = new Set<string>(MEMORY_ROWS);
const KNOWN_DISK_ROWS = new Set<string>(DISK_ROWS);

/** Reads row-specific regression ceilings for `baseRef` from a count-accepted.json file. */
export function parseAcceptedLimits(raw: unknown, baseRef: string, source: string): AcceptedLimits {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    throw new Error(`${source}: expected a JSON object`);
  }
  const acceptedRoot = (raw as { accepted?: unknown }).accepted;
  if (acceptedRoot === undefined) {
    return { instructions: {}, memory: {}, disk: {} };
  }
  if (!acceptedRoot || typeof acceptedRoot !== "object" || Array.isArray(acceptedRoot)) {
    throw new Error(`${source}: "accepted" must be an object keyed by base ref`);
  }
  const forRef = (acceptedRoot as Record<string, unknown>)[baseRef];
  if (forRef === undefined) {
    return { instructions: {}, memory: {}, disk: {} };
  }
  if (!forRef || typeof forRef !== "object" || Array.isArray(forRef)) {
    throw new Error(`${source}: accepted["${baseRef}"] must be an object`);
  }
  const instructions: Record<string, number> = {};
  const memory: Record<string, number> = {};
  const disk: Record<string, number> = {};
  for (const [key, value] of Object.entries(forRef as Record<string, unknown>)) {
    if (typeof value !== "number" || !Number.isFinite(value) || value < 0) {
      throw new Error(`${source}: accepted["${baseRef}"]["${key}"] must be a non-negative number`);
    }
    if (key.startsWith("instructions:")) {
      const row = key.slice("instructions:".length);
      if (!KNOWN_INSTRUCTION_ROWS.has(row)) {
        throw new Error(`${source}: unknown instruction row "${row}" in "${key}"`);
      }
      instructions[row] = value;
    } else if (key.startsWith("memory:")) {
      const row = key.slice("memory:".length);
      if (!KNOWN_MEMORY_ROWS.has(row)) {
        throw new Error(`${source}: unknown memory row "${row}" in "${key}"`);
      }
      memory[row] = value;
    } else if (key.startsWith("disk:")) {
      const row = key.slice("disk:".length);
      if (!KNOWN_DISK_ROWS.has(row)) {
        throw new Error(`${source}: unknown disk row "${row}" in "${key}"`);
      }
      disk[row] = value;
    } else {
      throw new Error(
        `${source}: accepted key "${key}" must start with "instructions:", "memory:", or "disk:"`,
      );
    }
  }
  return { instructions, memory, disk };
}

/** Prints a row for each count, and returns whether all are within the limit along with the recorded rows. */
function show(
  title: string,
  counts: Counts[],
  isMore: (then: number, now: number, name: string) => boolean,
  digits: number,
): { isWithin: boolean; rows: Record<string, CountRow> } {
  const line = (name: string, ...rest: string[]) =>
    console.log(name.padEnd(20) + rest.map((cell) => cell.padStart(16)).join(""));
  line(title, "older", "this", "change");
  const [then, now] = counts as [Counts, Counts];
  let isWithin = true;
  const rows: Record<string, CountRow> = {};
  const format = { minimumFractionDigits: digits, maximumFractionDigits: digits };
  for (const [name, n] of Object.entries(now)) {
    const older = then[name]!;
    const percent = (n / older - 1) * 100;
    const grew = isMore(older, n, name);
    isWithin &&= !grew;
    rows[name] = {
      before: older,
      after: n,
      changePercent: percent,
      over: grew,
    };
    const change = `${percent < 0 ? "" : "+"}${percent.toFixed(2)}%`;
    const [a, b] = [older, n].map((x) => x.toLocaleString("en-US", format)) as [string, string];
    line(name, a, b, change, ...(grew ? ["MORE"] : []));
  }
  return { isWithin, rows };
}

function fastCore(): string {
  try {
    // Of a processor with two kinds.
    return fs.readFileSync("/sys/devices/cpu_core/cpus", "utf8").split(/[-,\n]/)[0]!;
  } catch {
    return "0";
  }
}

export function assertMatchingZstd(
  older: Pick<BuildIdentity, "zstd">,
  target: Pick<BuildIdentity, "zstd">,
  allowMismatch = false,
): void {
  if (!allowMismatch && older.zstd !== target.zstd) {
    throw new Error(
      `zstd mismatch: older library uses "${older.zstd}" zstd while target library uses "${target.zstd}"; rebuild with \`bun run build:native\` (or \`bun scripts/ensure-native.mjs --release --ffi\`), or pass \`--allow-zstd-mismatch\``,
    );
  }
}

interface CompareOptions {
  limit: number;
  record?: { file?: string };
  library?: string;
  noBuild?: boolean;
  allowZstdMismatch?: boolean;
  accepted?: AcceptedLimits;
}

function compare(older: string, options: CompareOptions): boolean {
  const { limit, record, noBuild, allowZstdMismatch, accepted } = options;
  const targetLibrary = options.library ?? ownLibrary;
  const root = path.resolve(import.meta.dir, "..");
  if (record) {
    if (accepted) {
      throw new Error("--record cannot be combined with --accepted");
    }
    if (noBuild || options.library) {
      throw new Error("--record cannot be combined with --no-build or --lib");
    }
    if (allowZstdMismatch) {
      throw new Error("--record cannot be combined with --allow-zstd-mismatch");
    }
    if (limit > COUNT_LIMIT_PERCENT) {
      throw new Error(
        `--record requires --limit <= ${COUNT_LIMIT_PERCENT} (got ${limit}); document accepted regressions under accepted in last-release.json instead`,
      );
    }
    assertCleanReleaseInputs(root);
  }
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "count_"));
  // Copy before building so rebuilding target/release cannot overwrite `older`.
  const kept = path.join(tmp, "older.so");
  fs.copyFileSync(older, kept);
  if (!noBuild) {
    ensureReleaseNative();
  }
  const olderInfo = readBuildInfo(kept);
  const targetInfo = readBuildInfo(targetLibrary);
  assertMatchingZstd(olderInfo, targetInfo, allowZstdMismatch);
  let resolvedRecord:
    | { file?: string; previousTag: string; expectedInputs: ReleaseInputs }
    | undefined;
  if (record) {
    const { previousTag, inputs } = verifyRecordLibraries(root, targetInfo, olderInfo);
    resolvedRecord = { ...record, previousTag, expectedInputs: inputs };
  }
  const corpus = path.join(tmp, "corpus.jsonl");
  generateProtocolV2Corpus(corpus, DOCS + (SEGMENTS + 1) * SMALL + WRITTEN);
  const lines = fs.readFileSync(corpus, "utf8").trimEnd().split("\n");
  fs.writeFileSync(corpus, `${lines.slice(0, DOCS).join("\n")}\n`);
  generateProtocolV2Corpus(path.join(tmp, "plain.jsonl"), DOCS, { hasCustomer: false });
  fs.writeFileSync(path.join(tmp, "more.json"), `[${lines.slice(DOCS).join(",")}]`);
  const libraries = [kept, targetLibrary];
  const instructionsOf = (library: string): { instructions: Counts; diskMB: number } => {
    const best: Counts = {};
    let diskMB = Infinity;
    for (let round = 0; round < ROUNDS; round++) {
      const measured = runOne<{ counts: Counts; diskMB: number }>(
        ["taskset", "-c", fastCore()],
        "--one",
        library,
        tmp,
      );
      diskMB = Math.min(diskMB, measured.diskMB);
      for (const [name, n] of Object.entries(measured.counts)) {
        best[name] = Math.min(best[name] ?? Infinity, n);
      }
      fs.rmSync(path.join(tmp, "index"), { recursive: true });
    }
    return { instructions: best, diskMB };
  };
  const measured = libraries.map(instructionsOf);
  const instructions = show(
    "instructions",
    measured.map((m) => m.instructions),
    (then, now, name) => isOverPercent(then, now, accepted?.instructions[name] ?? limit),
    0,
  );
  writeShortDocuments(tmp);
  const checkMemory = (then: number, now: number, name: string) =>
    isOverMemory(then, now, name, accepted);
  const memory = show("most memory, MiB", memoryOf(libraries, tmp, checkMemory), checkMemory, 1);
  const disk = show(
    "disk, MB",
    measured.map((m) => Object.fromEntries(DISK_ROWS.map((row) => [row, m.diskMB]))),
    (then, now, name) => isOverDisk(then, now, name, accepted),
    2,
  );
  if (resolvedRecord) {
    const saved = recordLastReleaseSection(
      root,
      {
        count: {
          limitPercent: limit,
          instructions: instructions.rows,
          memoryMiB: memory.rows,
          diskMB: disk.rows,
        },
      },
      resolvedRecord,
    );
    console.log(`recorded count comparison to ${saved}`);
  }
  return instructions.isWithin && memory.isWithin && disk.isWithin;
}

/** Files for two rows of memory: documents of about 100 bytes, and one tiny document over and over. */
function writeShortDocuments(tmp: string): void {
  const own = Array.from({ length: OWN_DOCS }, (_, i) =>
    JSON.stringify({
      id: i + 1,
      name: `Item ${i % 9973} of shelf ${i % 101}`,
      brand: `brand ${(i * 7919) % 50021}`,
      price: ((i * 31) % 100003) / 4,
      in_stock: i % 2 === 0,
    }),
  );
  fs.writeFileSync(path.join(tmp, "own.jsonl"), `${own.join("\n")}\n`);
  fs.writeFileSync(path.join(tmp, "one.jsonl"), '{"id":1}\n'.repeat(LINES_OF_ONE_ID));
}

if (import.meta.main) {
  const args = process.argv.slice(2);
  if (args[0] === "--one") {
    console.log(JSON.stringify(countAll(args[1]!, args[2]!)));
    process.exit(0);
  }
  if (args[0] === "--memory") {
    work(args[3]!, args[1]!, args[2]!);
    console.log(mostMemory());
    process.exit(0);
  }
  if (!hasOwnTemp()) {
    process.exit(await runInOwnTemp(process.execPath, [import.meta.path, ...args]));
  }
  let limit = COUNT_LIMIT_PERCENT;
  let older: string | undefined;
  let library: string | undefined;
  let noBuild = false;
  let allowZstdMismatch = false;
  let acceptedFile: string | undefined;
  let baseRef: string | undefined;
  let record: { file?: string } | undefined;
  const requireValue = (flag: string, next: string | undefined): string => {
    if (!next || next.startsWith("-")) {
      throw new Error(`${flag} requires a value`);
    }
    return next;
  };
  for (let i = 0; i < args.length; i++) {
    const arg = args[i]!;
    if (arg === "--limit") {
      limit = Number(requireValue(arg, args[++i]));
    } else if (arg === "--lib") {
      library = requireValue(arg, args[++i]);
    } else if (arg === "--no-build") {
      noBuild = true;
    } else if (arg === "--allow-zstd-mismatch") {
      allowZstdMismatch = true;
    } else if (arg === "--accepted") {
      acceptedFile = requireValue(arg, args[++i]);
    } else if (arg === "--base-ref") {
      baseRef = requireValue(arg, args[++i]);
    } else if (arg === "--record") {
      record = {};
    } else if (arg.startsWith("--record=")) {
      const file = arg.slice("--record=".length);
      if (!file) {
        throw new Error("--record= requires a file path");
      }
      record = { file };
    } else if (!older) {
      older = arg;
    } else {
      throw new Error(`unexpected argument: ${arg}`);
    }
  }
  if (!older || !Number.isFinite(limit) || limit < 0) {
    throw new Error(
      "usage: bun bench/count.ts <older libtalonsearch_ffi.so> [--limit <non-negative percent>] [--lib <this.so>] [--no-build] [--allow-zstd-mismatch] [--accepted <file> --base-ref <ref>] [--record[=<file>]]",
    );
  }
  if ((acceptedFile !== undefined) !== (baseRef !== undefined)) {
    throw new Error("--accepted and --base-ref must be passed together");
  }
  const accepted =
    acceptedFile && baseRef
      ? parseAcceptedLimits(
          JSON.parse(fs.readFileSync(path.resolve(acceptedFile), "utf8")),
          baseRef,
          acceptedFile,
        )
      : undefined;
  process.exitCode = compare(path.resolve(older), {
    limit,
    record,
    library: library ? path.resolve(library) : undefined,
    noBuild,
    allowZstdMismatch,
    accepted,
  })
    ? 0
    : 1;
}

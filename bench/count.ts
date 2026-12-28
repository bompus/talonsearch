// Counts the processor instructions of usual searches, a write and a merge with this library and with an older one, to
// see added work before a timed run could show it. Needs no quiet machine. It does not replace a measurement of time,
// because some instructions take much longer than others. Everything goes through JSON, as from the Go, PHP and Python
// clients. Needs Linux and a C library built with `bun run build:native` for each side.
// Usage: bun bench/count.ts <older libtalonsearch_ffi.so> [--limit <percent, 0.5 unless given>]
// Exits 1 when a row grew by more than the limit.
import { cc, CString, dlopen, type Pointer } from "bun:ffi";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { generateProtocolV2Corpus } from "./corpus.ts";
import { ensureReleaseNative } from "./measure.ts";
import { hasOwnTemp, runInOwnTemp } from "../scripts/own-temp.ts";

const DOCS = 100_000;
const WRITTEN = 5_000;
// Small segments beside the large one, and documents still in memory, so that work for each of them shows.
const SEGMENTS = 5;
const SMALL = 500;
const ROUNDS = 3;
const ownLibrary = path.resolve(import.meta.dir, "../target/release/libtalonsearch_ffi.so");

const SEARCHES: Record<string, object> = {
  "one word": { query: "overtime" },
  "one rare word": { query: "subpoena" },
  "two words": { query: "registered nurse" },
  "either of two words": { query: "family | leave" },
  phrase: { query: '"paid family leave"' },
  "part of a word": { query: "@(title,code) *ueen*" },
  typo: { query: "reimbursment~1" },
  filter: { query: "handbook", filter: { tenant_id: 7, status: "active", year_min: 2023 } },
  "newest first": { query: "overtime", sort_by: "year_desc" },
  "with documents": { query: "overtime", include_docs: true },
  "with highlights": { query: "registered nurse", highlight: true },
};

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

/** The instructions of every row with one library, in a process of its own on one core, so with one thread. */
function countAll(library: string, dir: string): Record<string, number> {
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
  const { symbols: talon } = dlopen(library, {
    talon_build_and_open: { args: ["ptr", "ptr", "ptr", "u32"], returns: "ptr" },
    talon_exec_json: { args: ["ptr", "ptr"], returns: "ptr" },
    talon_free_str: { args: ["ptr"], returns: "void" },
  });
  const corpus = path.join(dir, "corpus.jsonl");
  const index = talon.talon_build_and_open(text(corpus), text(path.join(dir, "index")), null, 1);
  if (!index) {
    throw new Error(`${library} cannot build an index`);
  }
  const count = (command: object, times: number): number => {
    const answer = new BigUint64Array(1);
    const [exec, release] = [address(talon.talon_exec_json), address(talon.talon_free_str)];
    const least = own.least(exec, release, index, text(JSON.stringify(command)), times, answer);
    if (least === 0) {
      throw new Error(
        "another program uses the counters of this processor; try again when it is done",
      );
    }
    const said = new CString(Number(answer[0])).toString();
    if (!said.startsWith('{"ok":true')) {
      throw new Error(`${JSON.stringify(command).slice(0, 200)}: ${said}`);
    }
    return least;
  };
  const docs: object[] = JSON.parse(fs.readFileSync(path.join(dir, "more.json"), "utf8"));
  for (let i = 0; i <= SEGMENTS; i++) {
    count({ op: "upsert", docs: docs.splice(0, SMALL) }, 1);
    if (i < SEGMENTS) {
      count({ op: "flush_l0", threads: 1 }, 1);
    }
  }
  const counts: Record<string, number> = {};
  for (const [name, search] of Object.entries(SEARCHES)) {
    counts[name] = count({ op: "search_parsed", ...search }, 300);
  }
  counts["write"] = count({ op: "upsert", docs }, 1);
  counts["merge"] = count({ op: "compact" }, 1);
  return counts;
}

function fastCore(): string {
  try {
    // Of a processor with two kinds.
    return fs.readFileSync("/sys/devices/cpu_core/cpus", "utf8").split(/[-,\n]/)[0]!;
  } catch {
    return "0";
  }
}

function compare(older: string, limit: number): boolean {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "count_"));
  const corpus = path.join(tmp, "corpus.jsonl");
  generateProtocolV2Corpus(corpus, DOCS + (SEGMENTS + 1) * SMALL + WRITTEN);
  const lines = fs.readFileSync(corpus, "utf8").trimEnd().split("\n");
  fs.writeFileSync(corpus, `${lines.slice(0, DOCS).join("\n")}\n`);
  fs.writeFileSync(path.join(tmp, "more.json"), `[${lines.slice(DOCS).join(",")}]`);
  // The build can replace it, when it lies in this checkout.
  const kept = path.join(tmp, "older.so");
  fs.copyFileSync(older, kept);
  ensureReleaseNative();
  const least = [kept, ownLibrary].map((library) => {
    const best: Record<string, number> = {};
    for (let round = 0; round < ROUNDS; round++) {
      const self = ["bun", import.meta.path, "--one", library, tmp];
      const run = spawnSync("taskset", ["-c", fastCore(), ...self], { encoding: "utf8" });
      if (run.status !== 0) {
        throw new Error(`cannot count ${library}: ${run.error ?? run.stderr}`);
      }
      for (const [name, n] of Object.entries(JSON.parse(run.stdout) as Record<string, number>)) {
        best[name] = Math.min(best[name] ?? Infinity, n);
      }
      fs.rmSync(path.join(tmp, "index"), { recursive: true });
    }
    return best;
  });
  const [then, now] = least as [Record<string, number>, Record<string, number>];
  const line = (name: string, ...rest: string[]) =>
    console.log(name.padEnd(20) + rest.map((cell) => cell.padStart(16)).join(""));
  line("instructions", "older", "this", "change");
  let isWithin = true;
  for (const [name, n] of Object.entries(now)) {
    const percent = (n / then[name]! - 1) * 100;
    const isMore = percent > limit;
    isWithin &&= !isMore;
    const change = `${percent < 0 ? "" : "+"}${percent.toFixed(2)}%`;
    const [a, b] = [then[name]!, n].map((x) => x.toLocaleString("en-US")) as [string, string];
    line(name, a, b, change, ...(isMore ? ["MORE WORK"] : []));
  }
  return isWithin;
}

const args = process.argv.slice(2);
if (args[0] === "--one") {
  console.log(JSON.stringify(countAll(args[1]!, args[2]!)));
  process.exit(0);
}
if (!hasOwnTemp()) {
  process.exit(await runInOwnTemp(process.execPath, [import.meta.path, ...args]));
}
const at = args.indexOf("--limit");
const limit = at < 0 ? 0.5 : Number(args[at + 1]);
const [older] = at < 0 ? args : args.toSpliced(at, 2);
if (!older || Number.isNaN(limit)) {
  throw new Error("usage: bun bench/count.ts <older libtalonsearch_ffi.so> [--limit <percent>]");
}
process.exitCode = compare(path.resolve(older), limit) ? 0 : 1;

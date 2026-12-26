// Timing, memory and process helpers that every engine's script shares.
import { spawn, spawnSync, type ChildProcess, type SpawnOptions } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { Bench } from "tinybench";
import { corpusLines } from "./lines.ts";

/** Where the engines are unpacked and the runs keep their files (see README.md). */
export const ENGINES = path.resolve(
  process.env["COMPARE_DIR"] ?? path.join(import.meta.dir, "../../tmp/compare"),
);
export const DOCS = Number(process.env.DOCS ?? 200_000);
export const TYPO = "reimbursment";
export const WORK_DIR = path.join(ENGINES, "work");
export const CORPUS_JSONL = path.join(WORK_DIR, `c${DOCS}.jsonl`);
export const CORPUS_TSV = path.join(WORK_DIR, `c${DOCS}.tsv`);
export const PGROOT = path.join(ENGINES, "pgroot");
export const PGBIN = path.join(PGROOT, "usr/lib/postgresql/19/bin");
export const PGSHARE = path.join(PGROOT, "usr/share/postgresql/19");
export const PGLIB = path.join(PGROOT, "usr/lib/postgresql/19/lib");
export const PG_ENV: Record<string, string> = {
  ...(process.env as Record<string, string>),
  LD_LIBRARY_PATH: `${PGROOT}/usr/lib/x86_64-linux-gnu:${PGLIB}:${process.env.LD_LIBRARY_PATH ?? ""}`,
  GRN_PLUGINS_DIR: `${PGROOT}/usr/lib/x86_64-linux-gnu/groonga/plugins`,
};

export interface QueryResult {
  readonly ids: number[];
  readonly totalHits?: number;
  readonly sampleSnippet?: string;
  readonly supported: boolean;
  readonly note?: string;
}

export interface QueryTiming {
  readonly name: string;
  readonly supported: boolean;
  readonly note?: string;
  readonly verifiedHits: number;
  readonly totalHits?: number;
  readonly top5Ids: number[];
  readonly idsHash: string;
  readonly sampleSnippet?: string;
  readonly p50Ms?: number;
  readonly p99Ms?: number;
  readonly meanMs?: number;
  readonly opsPerSec?: number;
  readonly samples?: number;
  readonly bulk?: BulkWrite;
}

export interface ArmResult {
  readonly arm: string;
  readonly version: string;
  readonly round: number;
  /** The day it was measured, in local time: 2026-12-23. */
  readonly date: string;
  readonly mode: string;
  readonly corpusSha256: string;
  readonly docCount: number;
  readonly build: {
    readonly loadSec?: number;
    readonly indexSec?: number;
    readonly totalSec: number;
    readonly indexDiskMB: number;
    readonly totalDiskMB: number;
    readonly peakRssMB: number;
    readonly steadyRssMB: number;
    readonly ownMB?: number;
    readonly restartSec?: number;
  };
  readonly queries: Record<string, QueryTiming>;
  readonly notes: string[];
}

/** `rssMB` is PSS: pages that processes share count once in total. `ownMB` leaves file pages out. */
export function readProcRssMB(pid: number): { rssMB: number; hwmMB: number; ownMB: number } {
  try {
    const roll = fs.readFileSync(`/proc/${pid}/smaps_rollup`, "utf8");
    const g = (k: string) =>
      Number(roll.match(new RegExp(`^${k}:\\s+(\\d+) kB`, "m"))?.[1] ?? 0) / 1024;
    const hwm = fs.readFileSync(`/proc/${pid}/status`, "utf8").match(/^VmHWM:\s+(\d+)\s+kB/m);
    return {
      rssMB: g("Pss"),
      ownMB: g("Pss_Anon") + g("Pss_Shmem"),
      hwmMB: hwm ? Number(hwm[1]) / 1024 : 0,
    };
  } catch {
    return { rssMB: 0, hwmMB: 0, ownMB: 0 };
  }
}

export function readTreeRssMB(rootPid: number): {
  rssMB: number;
  hwmMB: number;
  ownMB: number;
  pids: number[];
} {
  // Collect rootPid and all descendant PIDs via /proc/*/stat
  const children = new Map<number, number[]>();
  for (const entry of fs.readdirSync("/proc")) {
    if (!/^\d+$/.test(entry)) {
      continue;
    }
    const pid = Number(entry);
    try {
      const stat = fs.readFileSync(`/proc/${pid}/stat`, "utf8");
      const closeIdx = stat.lastIndexOf(")");
      if (closeIdx < 0) {
        continue;
      }
      const fields = stat.slice(closeIdx + 2).split(" ");
      const ppid = Number(fields[1]);
      const arr = children.get(ppid) ?? [];
      arr.push(pid);
      children.set(ppid, arr);
    } catch {
      // process exited
    }
  }
  const visited: number[] = [];
  const queue = [rootPid];
  const seen = new Set<number>([rootPid]);
  while (queue.length > 0) {
    const cur = queue.shift()!;
    visited.push(cur);
    for (const ch of children.get(cur) ?? []) {
      if (!seen.has(ch)) {
        seen.add(ch);
        queue.push(ch);
      }
    }
  }
  let rssMB = 0;
  let hwmMB = 0;
  let ownMB = 0;
  for (const pid of visited) {
    const m = readProcRssMB(pid);
    rssMB += m.rssMB;
    hwmMB += m.hwmMB;
    ownMB += m.ownMB;
  }
  return {
    rssMB: Math.round(rssMB * 10) / 10,
    hwmMB: Math.round(hwmMB * 10) / 10,
    ownMB: Math.round(ownMB * 10) / 10,
    pids: visited,
  };
}

export function dirSizeBytes(dirPath: string): number {
  let total = 0;
  const walk = (p: string) => {
    let st: fs.Stats;
    try {
      st = fs.lstatSync(p);
    } catch {
      return;
    }
    if (st.isDirectory()) {
      for (const name of fs.readdirSync(p)) {
        walk(path.join(p, name));
      }
    } else if (st.isFile()) {
      total += st.size;
    }
  };
  walk(dirPath);
  return total;
}

export async function timeOnceSec(name: string, fn: () => Promise<void> | void): Promise<number> {
  const b = new Bench({
    time: 0.001,
    iterations: 1,
    warmup: false,
    warmupTime: 0,
    warmupIterations: 0,
    throws: true,
  });
  // Always async wrapper so tinybench 6.2.5 executes strictly 1 sample without sync pre-probe
  b.add(name, async () => {
    await fn();
  });
  await b.run();
  const res = b.tasks[0]!.result;
  if (res.state !== "completed") {
    throw new Error(`timeOnceSec ${name} failed: ${String((res as { error?: unknown }).error)}`);
  }
  return Number((res.latency.mean / 1000).toFixed(3));
}

export function hashIds(ids: readonly number[]): string {
  return createHash("sha256").update(ids.join(",")).digest("hex").slice(0, 12);
}

export async function measureQueryTask(
  name: string,
  fn: () => Promise<QueryResult> | QueryResult,
  opts?: {
    /** Counts every match, outside the timing. */
    countFn?: () => Promise<number | undefined> | number;
  },
): Promise<QueryTiming> {
  if (BULK) {
    const none = { name, supported: false, verifiedHits: 0, top5Ids: [], idsHash: "" };
    return name.startsWith("Q10") ? { ...none, bulk: await bulkWrite() } : none;
  }
  // 1. Functional verification outside timed region
  const first = await fn();
  const totalHits = opts?.countFn ? await opts.countFn() : first.totalHits;
  const base: QueryTiming = {
    name,
    supported: first.supported,
    note: first.note,
    verifiedHits: first.ids.length,
    totalHits,
    top5Ids: first.ids.slice(0, 5),
    idsHash: hashIds(first.ids),
    sampleSnippet: first.sampleSnippet,
  };
  if (!first.supported) {
    return base;
  }

  // 2. Tinybench timing
  const bench = new Bench({
    time: 250,
    warmupTime: 80,
    warmupIterations: 2,
    iterations: DOCS > 200_000 ? 7 : 15,
    throws: true,
  });
  let sink = 0;
  bench.add(name, async () => {
    const r = await fn();
    sink += r.ids.length;
  });
  await bench.run();
  const task = bench.tasks[0]!;
  const res = task.result;
  if (res.state !== "completed") {
    throw new Error(
      `Tinybench task ${name} did not complete (state=${res.state}): ${String((res as { error?: unknown }).error)}`,
    );
  }
  if (sink < 0) {
    console.log(sink);
  }
  return {
    ...base,
    p50Ms: Number(res.latency.p50.toFixed(4)),
    p99Ms: Number(res.latency.p99.toFixed(4)),
    meanMs: Number(res.latency.mean.toFixed(4)),
    opsPerSec: Number(res.throughput.mean.toFixed(1)),
    samples: res.latency.samplesCount,
  };
}

const atEnd: (() => void)[] = [];
process.on("exit", () => {
  for (const f of atEnd.toReversed()) {
    try {
      f();
    } catch (e) {
      console.error(e);
    }
  }
});
for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"] as const) {
  process.on(signal, () => process.exit(1));
}

/** Runs `f` when the script ends, also when it failed or was stopped. The last one runs first. */
export function whenDone(f: () => void): void {
  atEnd.push(f);
}

function deleteWhenDone(dir: string): string {
  whenDone(() => fs.rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }));
  return dir;
}

/** An empty directory for one run, deleted when the script ends. */
export function runDirectory(name: string): string {
  const dir = path.join(WORK_DIR, `run-${name}`);
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(dir, { recursive: true });
  return deleteWhenDone(dir);
}

/** A short path for Unix sockets, which cannot be longer than 107 bytes. */
export function socketDirectory(): string {
  return deleteWhenDone(fs.mkdtempSync(path.join(os.tmpdir(), "compare-")));
}

const hasEnded = (p: ChildProcess): boolean => p.exitCode !== null || p.signalCode !== null;

function killTree(p: ChildProcess): void {
  if (p.pid && !hasEnded(p)) {
    for (const pid of readTreeRssMB(p.pid).pids) {
      try {
        process.kill(pid, "SIGKILL");
      } catch {
        // It has ended meanwhile.
      }
    }
  }
}

/** Starts a server that does not outlive the script. */
export function startServer(bin: string, args: string[], options: SpawnOptions): ChildProcess {
  const p = spawn(bin, args, options);
  whenDone(() => killTree(p));
  return p;
}

/** Fails when a server that this script did not start would get its documents. */
export async function requireFreePort(port: number): Promise<void> {
  const socket = { data() {} };
  const other = await Bun.connect({ hostname: "127.0.0.1", port, socket }).catch(() => undefined);
  if (other) {
    other.end();
    throw new Error(`something else is listening on port ${port}`);
  }
}

/** Asks again while `isDone` says no, for an hour at most. An error, or the server's end, ends it. */
export async function waitFor(
  what: string,
  p: ChildProcess,
  isDone: () => Promise<boolean>,
  everyMs = 50,
): Promise<void> {
  const deadline = Date.now() + 3_600_000;
  while (!(await isDone())) {
    if (hasEnded(p)) {
      throw new Error(`the server ended while waiting for ${what}`);
    }
    if (Date.now() > deadline) {
      throw new Error(`timed out waiting for ${what}`);
    }
    await Bun.sleep(everyMs);
  }
}

export function waitForSocket(unix: string, p: ChildProcess): Promise<void> {
  return waitFor(unix, p, () =>
    Bun.connect({ unix, socket: { data() {} } }).then(
      (s) => {
        s.end();
        return true;
      },
      () => false,
    ),
  );
}

export function waitForHttp(url: string, p: ChildProcess): Promise<void> {
  return waitFor(url, p, () =>
    fetch(url).then(
      (r) => r.ok,
      () => false,
    ),
  );
}

/** The day in local time, as `date +%F` prints it. */
export function localDate(at = new Date()): string {
  return at.toLocaleDateString("sv");
}

/** Fails when the engine does not hold every document after the build. */
export function requireAllDocuments(found: number): void {
  if (found !== DOCS) {
    throw new Error(`the engine holds ${found} documents, not ${DOCS}`);
  }
}

export function loadCorpusMeta(): { docCount: number; jsonlSha256: string } {
  return { docCount: DOCS, jsonlSha256: `${fs.statSync(CORPUS_JSONL).size} bytes, seed 20261220` };
}

/** Takes an index's files out of the system's cache, so that memory counts what searches read. */
export function dropFromCache(dir: string): void {
  spawnSync("sync", ["-f", dir]);
  for (const e of fs.readdirSync(dir, { withFileTypes: true, recursive: true })) {
    if (e.isFile()) {
      spawnSync("dd", [
        `of=${path.join(e.parentPath, e.name)}`,
        "oflag=nocache",
        "conv=notrunc,fdatasync",
        "count=0",
      ]);
    }
  }
}

/** Ends a server and what it has started, by force after `graceMs`. */
export async function stopProc(p: ChildProcess, graceMs = 300_000): Promise<void> {
  if (hasEnded(p)) {
    return;
  }
  const gone = new Promise((r) => p.once("exit", r));
  p.kill("SIGTERM");
  const hard = setTimeout(() => killTree(p), graceMs);
  await gone;
  clearTimeout(hard);
}

export function readFreshDoc(seq: number): {
  id: number;
  tenant_id: number;
  category: string;
  status: string;
  year: number;
  code: string;
  title: string;
  body: string;
  token: string;
} {
  const id = DOCS + 100_000 + seq;
  // Use a unique 10-char hash suffix so typo-tolerant engines (Meilisearch/Typesense) never match earlier probe docs
  const suffix = createHash("sha256").update(`fresh-${seq}`).digest("hex").slice(0, 10);
  const token = `qz${suffix}v`;
  return {
    id,
    tenant_id: 7,
    category: "policy",
    status: "active",
    year: 2026,
    code: `FRESH-2026-${String(seq).padStart(6, "0")}`,
    title: `California Paid Family Leave ${token} Update`,
    body: `Immediate live search verification document ${token} covering registered nurse overtime and employee handbook compliance.`,
    token,
  };
}

/** With BULK=1, a run times no searches. It writes 100,000 more documents instead, 1,000 at a time. */
const BULK = process.env.BULK === "1";
const BULK_DOCS = 100_000;

export interface BulkWrite {
  /** From the first write until the last document is found. */
  readonly ms: number;
  readonly slowestMs: number;
  /** The engine's own memory before, at most until five seconds after the writes, and then. */
  readonly beforeMB: number;
  readonly peakMB: number;
  readonly afterMB: number;
}
export type BulkDoc = Record<"category" | "status" | "code" | "title" | "body", string> &
  Record<"id" | "tenant_id" | "year", number>;

interface Bulk {
  pid: number;
  write: (docs: BulkDoc[]) => unknown;
  find: (token: string) => number[] | Promise<number[]>;
  check?: () => unknown;
}
let bulk: Bulk | undefined;

/**
 * Says how to write many documents, and in which process the engine runs. Call before Q10 is measured.
 * `find` makes what was written searchable, or waits until it is, and returns the IDs that have the word. An
 * engine that answers before it has read a batch needs `check`, which throws if one failed. It is not timed.
 */
export function forBulk(
  pid: number,
  write: Bulk["write"],
  find: Bulk["find"],
  check?: Bulk["check"],
): void {
  bulk = { pid, write, find, check };
}

/** Follows the memory of an engine, from now on. `peak` answers with the most since it was last asked. */
function watchPeak(pid: number): { peak: () => Promise<number>; end: () => void } {
  const worker = new Worker(new URL("./peak.ts", import.meta.url).href);
  const peak = () =>
    new Promise<number>((resolve, reject) => {
      worker.onmessage = (e) => resolve(e.data as number);
      worker.onerror = (e) => reject(new Error(e.message));
      worker.postMessage(pid);
    });
  return { peak, end: () => worker.terminate() };
}

async function bulkWrite(): Promise<BulkWrite> {
  if (!bulk) {
    throw new Error("this engine's script does not say how to write many documents");
  }
  const { pid, write, find, check } = bulk;
  const docs: BulkDoc[] = [];
  for (const line of corpusLines(CORPUS_JSONL)) {
    const doc = JSON.parse(line) as BulkDoc;
    // Past the IDs of every size.
    docs.push({ ...doc, id: 20_000_000 + doc.id });
    if (docs.length === BULK_DOCS) {
      break;
    }
  }
  // A word that no other document has.
  const { token } = readFreshDoc(0);
  const last = docs.at(-1)!;
  last.body += ` ${token}`;
  const watch = watchPeak(pid);
  try {
    // An embedded engine shares its process with the watcher, which is then in every figure.
    await watch.peak();
    Bun.gc(true);
    await Bun.sleep(3000);
    await watch.peak();
    const beforeMB = readTreeRssMB(pid).ownMB;
    let slowestMs = 0;
    const start = performance.now();
    for (let i = 0; i < docs.length; i += 1000) {
      const at = performance.now();
      await write(docs.slice(i, i + 1000));
      slowestMs = Math.max(slowestMs, performance.now() - at);
    }
    const found = await find(token);
    const ms = performance.now() - start;
    const writeMB = await watch.peak();
    if (found.length !== 1 || Number(found[0]) !== last.id) {
      throw new Error(`the last document is ${last.id}, found: ${JSON.stringify(found)}`);
    }
    await check?.();
    Bun.gc(true);
    await Bun.sleep(5000);
    // An engine can still merge what was written, and need more memory for that than for the writes.
    const peakMB = Math.max(beforeMB, writeMB, await watch.peak());
    return { ms, slowestMs, beforeMB, peakMB, afterMB: readTreeRssMB(pid).ownMB };
  } finally {
    watch.end();
  }
}

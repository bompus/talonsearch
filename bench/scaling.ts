// Reproducible multi-million-document scaling sweep (200K -> 10M docs) using the exact same
// Protocol v2 corpus generator as the 12-engine comparison and bench/run.ts so every
// number across the repository aligns.
// One run can be off by half, so each size is built 3 times and searched in 5 fresh processes and 5
// fresh servers, and the medians are kept.
// Usage: bun bench/scaling.ts [--write]
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { TalonHttpClient } from "../packages/talonsearch/src/http.ts";
import { TalonNativeIndex } from "../packages/talonsearch/src/native-bun.ts";
import type { AnyDoc } from "../packages/talonsearch/src/types.ts";
import {
  CORPUS_FIELDS,
  FILTERS,
  generateProtocolV2Corpus,
  PLAIN_FIELDS,
  type Filter,
} from "./corpus.ts";
import {
  dirSizeBytes,
  dropFromCache,
  ensureReleaseNative,
  measureAsyncP50,
  measureEach,
  measureP50,
} from "./measure.ts";

const REPO_ROOT = path.resolve(import.meta.dir, "..");
const DAEMON_BIN = path.join(REPO_ROOT, "target/release/talonsearchd");
const writeOut = process.argv.includes("--write");
const threads = Math.max(1, Math.min(12, Math.floor(os.cpus().length / 2)));

const TIERS = [
  { docs: 200_000, label: "200K docs" },
  { docs: 1_000_000, label: "1M docs" },
  { docs: 2_500_000, label: "2.5M docs" },
  { docs: 5_000_000, label: "5M docs" },
  { docs: 10_000_000, label: "10M docs" },
] as const;

function readRssMB(pid: number): number {
  try {
    const status = fs.readFileSync(`/proc/${pid}/status`, "utf8");
    const m = /^VmRSS:\s+(\d+)\s+kB/m.exec(status);
    return m ? Number((Number(m[1]) / 1024).toFixed(1)) : 0;
  } catch {
    return 0;
  }
}

const measureP50Us = (fn: () => void, warmups = 150, runs = 300) =>
  Number((measureP50(fn, warmups, runs) * 1000).toFixed(1));

const measureAsyncP50Us = async (fn: () => Promise<unknown>, warmups = 30, runs = 150) =>
  Number(((await measureAsyncP50(fn, warmups, runs)) * 1000).toFixed(1));

const BUILDS = 3;
const ROUNDS = 5;

function median(values: number[]): number {
  return values.toSorted((a, b) => a - b)[values.length >> 1] ?? 0;
}

/** The median of each number over several rounds. */
function medians<K extends string>(rounds: Record<K, number>[]): Record<K, number> {
  const keys = Object.keys(rounds[0] ?? {}) as K[];
  return Object.fromEntries(keys.map((k) => [k, median(rounds.map((r) => r[k]))])) as Record<
    K,
    number
  >;
}

/** Searches that differ in their filter only: the mean, and the slowest one. */
function filterRound(native: TalonNativeIndex<AnyDoc>, filters: Filter[]): [number, number] {
  const search = (filter: Filter) => () =>
    native.search("handbook", { filter, need_exact_total: true });
  const { mean, slowest } = measureEach(filters.map(search), 10, 30);
  return [Number((mean * 1000).toFixed(1)), Number((slowest * 1000).toFixed(1))];
}

/** One round of searches in documents without a customer. */
function plainRound(idxDir: string) {
  const native = TalonNativeIndex.open<AnyDoc>(idxDir);
  const [status, statusSlowest] = filterRound(native, FILTERS.status);
  const [statusAndYear, statusAndYearSlowest] = filterRound(native, FILTERS.status_and_year);
  const [year, yearSlowest] = filterRound(native, FILTERS.year);
  native.close();
  return { status, statusSlowest, statusAndYear, statusAndYearSlowest, year, yearSlowest };
}

/** One round of searches in this process. */
function searchRound(idxDir: string, docs: number) {
  const native = TalonNativeIndex.open<AnyDoc>(idxDir);
  const [Q7_acl, Q7_acl_slowest] = filterRound(native, FILTERS.customer);
  const qWarm = () => native.search("overtime");
  let freshSeq = 0;
  const embeddedUs = {
    Q1_common: measureP50Us(qWarm),
    Q2_stem: measureP50Us(() => native.search("nurses", { need_exact_total: true })),
    Q3_or: measureP50Us(() => native.search("family | leave")),
    Q4_phrase: measureP50Us(() => native.search('"paid family leave"')),
    Q5_infix: measureP50Us(() => native.search("@(title,code) *ueen*", { need_exact_total: true })),
    Q6_rare: measureP50Us(() => native.search("subpoena", { need_exact_total: true })),
    // The mean of all customers.
    Q7_acl,
    Q7_acl_slowest,
    Q8_fuzzy: measureP50Us(() => native.search("reimbursment~1")),
    Q9_snippet: measureP50Us(
      () =>
        native.searchStructured({
          query: { kind: "phrase", terms: ["registered", "nurse"], highlight: true },
          limit: 20,
        }),
      30,
      100,
    ),
    getDoc: measureP50Us(() => native.getDoc(Math.floor(docs / 2))),
    Q10_freshness: measureP50Us(
      () => {
        freshSeq++;
        const tok = `qzf${docs}x${freshSeq}v`;
        native.upsert({
          id: docs + 100_000 + freshSeq,
          tenant_id: 7,
          category: "policy",
          status: "active",
          year: 2026,
          code: `FRESH-${freshSeq}`,
          title: `Fresh ${tok} Leave`,
          body: `Live write verification ${tok} document.`,
        });
        native.search(tok, { limit: 5 });
      },
      10,
      50,
    ),
  };
  native.close();
  // The documents written above must not count towards the server's memory.
  fs.rmSync(path.join(idxDir, "l0.wal"), { force: true });
  return embeddedUs;
}

async function meanOfCustomers(http: TalonHttpClient): Promise<number> {
  let sum = 0;
  for (const filter of FILTERS.customer) {
    const search = () => http.search("bench", "handbook", { filter, need_exact_total: true });
    sum += await measureAsyncP50Us(search, 5, 20);
  }
  return Number((sum / FILTERS.customer.length).toFixed(1));
}

/** One round against a server of its own, and the memory it holds at the end. */
async function serverRound(tmp: string, dataDir: string) {
  dropFromCache(dataDir);
  const httpUnix = path.join(tmp, "http.sock");
  const daemon: ChildProcess = spawn(
    DAEMON_BIN,
    ["--data-dir", dataDir, "--http", "none", "--http-unix", httpUnix],
    { stdio: ["ignore", "pipe", "inherit"] },
  );
  const stopped = new Promise((resolve) => daemon.once("close", resolve));
  try {
    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("daemon timeout")), 15_000);
      let buf = "";
      daemon.stdout?.on("data", (c: Buffer) => {
        buf += c.toString("utf8");
        if (buf.includes("READY")) {
          clearTimeout(timer);
          resolve();
        }
      });
    });

    const http = new TalonHttpClient({ baseUrl: "http://localhost", unix: httpUnix });
    const daemonUs = {
      Q1_common: await measureAsyncP50Us(() => http.search("bench", "overtime")),
      Q3_or: await measureAsyncP50Us(() => http.search("bench", "family | leave")),
      Q4_phrase: await measureAsyncP50Us(() => http.search("bench", '"paid family leave"')),
      Q7_acl: await meanOfCustomers(http),
      Q9_snippet: await measureAsyncP50Us(
        () =>
          http.searchStructured("bench", {
            query: { kind: "phrase", terms: ["registered", "nurse"], highlight: true },
            limit: 20,
          }),
        20,
        80,
      ),
    };
    return { daemonUs, daemonRssMB: daemon.pid ? readRssMB(daemon.pid) : 0 };
  } finally {
    daemon.kill("SIGTERM");
    await stopped;
  }
}

async function runTier(docs: number, label: string) {
  const baseTmp =
    process.env["TALONSEARCH_BENCH_TMP"] ??
    (docs >= 1_000_000 && fs.existsSync("/var/tmp") ? "/var/tmp" : os.tmpdir());
  const tmp = fs.mkdtempSync(path.join(baseTmp, `talon_scale_${docs}_`));
  try {
    const jsonl = path.join(tmp, "corpus.jsonl");
    const rawBytes = generateProtocolV2Corpus(jsonl, docs);
    const rawMB = Number((rawBytes / 1048576).toFixed(2));

    const dataDir = path.join(tmp, "data");
    const idxDir = path.join(dataDir, "bench");
    const schema = { fields: CORPUS_FIELDS };
    const t0 = performance.now();
    const native = TalonNativeIndex.buildAndOpen(jsonl, idxDir, { schema, threads });
    let buildSec = Number(((performance.now() - t0) / 1000).toFixed(3));
    const stats = native.stats();
    const diskBytes = dirSizeBytes(idxDir);
    const diskMB = Number((diskBytes / 1048576).toFixed(2));
    const bytesPerDoc = Math.round(diskBytes / docs);
    const diskRatio = Number((diskBytes / rawBytes).toFixed(3));
    native.close();
    const buildSecs = [buildSec];
    for (let i = 1; i < BUILDS; i++) {
      const again = path.join(tmp, "again");
      const t1 = performance.now();
      const other = TalonNativeIndex.buildAndOpen(jsonl, again, { schema, threads });
      buildSecs.push(Number(((performance.now() - t1) / 1000).toFixed(3)));
      other.close();
      fs.rmSync(again, { recursive: true });
    }
    buildSec = median(buildSecs);
    const docsPerSec = Math.round(docs / buildSec);
    const rawMBPerSec = Number((rawMB / buildSec).toFixed(1));

    const plainJsonl = path.join(tmp, "plain.jsonl");
    generateProtocolV2Corpus(plainJsonl, docs, { hasCustomer: false });
    const plainDir = path.join(tmp, "plain");
    const t2 = performance.now();
    const plainSchema = { fields: PLAIN_FIELDS };
    TalonNativeIndex.buildAndOpen(plainJsonl, plainDir, { schema: plainSchema, threads }).close();
    const plainBuildSec = Number(((performance.now() - t2) / 1000).toFixed(3));
    fs.rmSync(plainJsonl);

    const plainSearches: ReturnType<typeof plainRound>[] = [];
    const searches: ReturnType<typeof searchRound>[] = [];
    const servers: Awaited<ReturnType<typeof serverRound>>[] = [];
    const runAlone = (...args: string[]) => {
      const r = spawnSync(process.execPath, [import.meta.path, ...args], { encoding: "utf8" });
      if (r.status !== 0) {
        throw new Error(`searches at ${label}: ${r.stderr}`);
      }
      return JSON.parse(r.stdout);
    };
    for (let i = 0; i < ROUNDS; i++) {
      searches.push(runAlone("--searches", idxDir, `${docs}`));
      plainSearches.push(runAlone("--plain-searches", plainDir));
      servers.push(await serverRound(tmp, dataDir));
    }
    const embeddedUs = medians(searches);
    const daemonUs = medians(servers.map((r) => r.daemonUs));
    const daemonRssMB = median(servers.map((r) => r.daemonRssMB));
    console.error(
      `[scaling] ${label}: builds ${buildSecs.join(" ")} s; server ${servers.map((r) => r.daemonRssMB).join(" ")} MB; substring ${searches.map((r) => r.Q5_infix).join(" ")}`,
    );

    return {
      docs,
      label,
      rawMB,
      segments: stats.segment_count,
      buildSec,
      docsPerSec,
      rawMBPerSec,
      diskMB,
      bytesPerDoc,
      diskRatio,
      daemonRssMB,
      embeddedUs,
      daemonUs,
      withoutCustomer: {
        buildSec: plainBuildSec,
        diskMB: Number((dirSizeBytes(plainDir) / 1048576).toFixed(2)),
        embeddedUs: medians(plainSearches),
      },
    };
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

async function main(): Promise<void> {
  ensureReleaseNative();
  const tiers = [];
  for (const t of TIERS) {
    console.error(`[scaling] running ${t.label}...`);
    const res = await runTier(t.docs, t.label);
    console.error(
      `[scaling] ${t.label}: build=${res.buildSec}s disk=${res.diskMB}MB rss=${res.daemonRssMB}MB Q1=${res.embeddedUs.Q1_common}us Q4=${res.embeddedUs.Q4_phrase}us`,
    );
    tiers.push(res);
  }
  const out = {
    date: new Date().toISOString().slice(0, 10),
    threads,
    environment:
      "Linux x86_64, 24 vCPUs, NVMe, deterministic Protocol v2 corpus (~638 B/doc, seed 20261220), bounded 256 MiB waves",
    tiers,
  };
  if (writeOut) {
    fs.writeFileSync(
      path.join(REPO_ROOT, "bench/results/scaling-10m.json"),
      `${JSON.stringify(out, null, 2)}\n`,
    );
  }
  console.log(JSON.stringify(out, null, 2));
}

const [mode, idxDir, docs] = process.argv.slice(2);
if (mode === "--searches" && idxDir) {
  console.log(JSON.stringify(searchRound(idxDir, Number(docs))));
} else if (mode === "--plain-searches" && idxDir) {
  console.log(JSON.stringify(plainRound(idxDir)));
} else {
  await main();
}

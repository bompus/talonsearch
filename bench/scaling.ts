// Reproducible multi-million-document scaling sweep (200K -> 10M docs) using the exact same
// Protocol v2 corpus generator as the 200K 12-engine shootout and bench/run.ts so every 200K
// number across the repository aligns.
// Usage: bun bench/scaling.ts [--write]
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { TalonHttpClient } from "../packages/talonsearch/src/http.ts";
import { TalonNativeIndex } from "../packages/talonsearch/src/native-bun.ts";
import { generateProtocolV2Corpus } from "./corpus.ts";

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

function ensureReleaseNative(): void {
  const res = spawnSync("bun", ["scripts/ensure-native.mjs", "--release"], {
    cwd: REPO_ROOT,
    stdio: "inherit",
  });
  if (res.status !== 0) {
    throw new Error("failed to build release native binaries");
  }
}

function dirSizeBytes(dir: string): number {
  let total = 0;
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    const fp = path.join(dir, e.name);
    total += e.isDirectory() ? dirSizeBytes(fp) : fs.statSync(fp).size;
  }
  return total;
}

function readRssMB(pid: number): number {
  try {
    const status = fs.readFileSync(`/proc/${pid}/status`, "utf8");
    const m = /^VmRSS:\s+(\d+)\s+kB/m.exec(status);
    return m ? Number((Number(m[1]) / 1024).toFixed(1)) : 0;
  } catch {
    return 0;
  }
}

function measureP50Us(fn: () => void, warmups = 150, runs = 300): number {
  for (let i = 0; i < warmups; i++) {
    fn();
  }
  const times: number[] = [];
  for (let i = 0; i < runs; i++) {
    const t0 = performance.now();
    fn();
    times.push((performance.now() - t0) * 1000);
  }
  times.sort((a, b) => a - b);
  return Number((times[Math.floor(times.length / 2)] ?? 0).toFixed(1));
}

async function measureAsyncP50Us(
  fn: () => Promise<unknown>,
  warmups = 30,
  runs = 150,
): Promise<number> {
  for (let i = 0; i < warmups; i++) {
    await fn();
  }
  const times: number[] = [];
  for (let i = 0; i < runs; i++) {
    const t0 = performance.now();
    await fn();
    times.push((performance.now() - t0) * 1000);
  }
  times.sort((a, b) => a - b);
  return Number((times[Math.floor(times.length / 2)] ?? 0).toFixed(1));
}

async function runTier(docs: number, label: string) {
  const baseTmp =
    process.env["TALONSEARCH_BENCH_TMP"] ??
    (docs >= 1_000_000 && fs.existsSync("/var/tmp") ? "/var/tmp" : os.tmpdir());
  const tmp = fs.mkdtempSync(path.join(baseTmp, `talon_scale_${docs}_`));
  let daemon: ChildProcess | null = null;
  try {
    const jsonl = path.join(tmp, "corpus.jsonl");
    const rawBytes = generateProtocolV2Corpus(jsonl, docs);
    const rawMB = Number((rawBytes / 1048576).toFixed(2));

    const dataDir = path.join(tmp, "data");
    const idxDir = path.join(dataDir, "bench");
    const t0 = performance.now();
    const native = TalonNativeIndex.buildAndOpen(jsonl, idxDir, { threads });
    const buildSec = Number(((performance.now() - t0) / 1000).toFixed(3));
    const stats = native.stats();
    const diskBytes = dirSizeBytes(idxDir);
    const diskMB = Number((diskBytes / 1048576).toFixed(2));
    const bytesPerDoc = Math.round(diskBytes / docs);
    const diskRatio = Number((diskBytes / rawBytes).toFixed(3));
    const docsPerSec = Math.round(docs / buildSec);
    const rawMBPerSec = Number((rawMB / buildSec).toFixed(1));

    const qWarm = () => native.search("overtime");
    let freshSeq = 0;
    const embeddedUs = {
      Q1_common: measureP50Us(qWarm),
      Q2_stem: measureP50Us(() => native.search("nurses", { need_exact_total: true })),
      Q3_or: measureP50Us(() => native.search("family | leave")),
      Q4_phrase: measureP50Us(() => native.search('"paid family leave"')),
      Q5_infix: measureP50Us(() =>
        native.search("@(title,code) *ueen*", { need_exact_total: true }),
      ),
      Q6_rare: measureP50Us(() => native.search("subpoena", { need_exact_total: true })),
      Q7_acl: measureP50Us(() =>
        native.search("handbook", {
          filter: { tenant_id: 7, status: "active", year_min: 2023 },
          need_exact_total: true,
        }),
      ),
      Q8_fuzzy: measureP50Us(() => native.search("reimbursment~1")),
      Q9_snippet: measureP50Us(
        () =>
          native.searchStructured({
            query: { kind: "phrase", terms: ["registered", "nurse"], highlight_body: true },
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

    // Remove the live probe WAL before measuring steady daemon RSS on the built index
    const walPath = path.join(idxDir, "l0.wal");
    if (fs.existsSync(walPath)) {
      fs.unlinkSync(walPath);
    }

    const httpUnix = path.join(tmp, "http.sock");
    daemon = spawn(DAEMON_BIN, ["--data-dir", dataDir, "--http", "none", "--http-unix", httpUnix], {
      stdio: ["ignore", "pipe", "pipe"],
    });
    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("daemon timeout")), 15_000);
      let buf = "";
      daemon?.stdout?.on("data", (c: Buffer) => {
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
      Q7_acl: await measureAsyncP50Us(() =>
        http.search("bench", "handbook", {
          filter: { tenant_id: 7, status: "active", year_min: 2023 },
          need_exact_total: true,
        }),
      ),
      Q9_snippet: await measureAsyncP50Us(
        () =>
          http.searchStructured("bench", {
            query: { kind: "phrase", terms: ["registered", "nurse"], highlight_body: true },
            limit: 20,
          }),
        20,
        80,
      ),
    };
    const daemonRssMB = daemon.pid ? readRssMB(daemon.pid) : 0;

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
    };
  } finally {
    daemon?.kill("SIGTERM");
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
      "Linux x86_64, 24 vCPUs, NVMe, deterministic Protocol v2 corpus (~666 B/doc, seed 20261220), bounded 256 MiB waves",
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

await main();

// Self-contained reproducible benchmark for TalonSearch (`bun run bench:quick` or `--docs 200000`).
// Generates the deterministic Protocol v2 corpus (127.17 MB at 200,000 docs, seed 20261220),
// builds an index, measures disk/build/latency across Native FFI (embedded), Hybrid read_only_live,
// and HTTP/UDS daemon, and writes bench/results/latest.json.
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { TalonHttpClient } from "../packages/talonsearch/src/http.ts";
import { TalonNativeIndex } from "../packages/talonsearch/src/native-bun.ts";
import { generateProtocolV2Corpus } from "./corpus.ts";

const REPO_ROOT = path.resolve(import.meta.dir, "..");
const DAEMON_BIN = path.join(REPO_ROOT, "target/release/talonsearchd");

const docsArgIdx = process.argv.indexOf("--docs");
const numDocs = docsArgIdx >= 0 ? Number(process.argv[docsArgIdx + 1]) : 50_000;
const writeLatest = process.argv.includes("--write-latest") || numDocs >= 200_000;
const threads = Math.max(1, Math.min(12, Math.floor(os.cpus().length / 2)));

function ensureReleaseNative(): void {
  const res = spawnSync("bun", ["scripts/ensure-native.mjs", "--release"], {
    cwd: REPO_ROOT,
    stdio: "inherit",
  });
  if (res.status !== 0) {
    throw new Error("failed to ensure release native binaries before benchmarking");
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

function measureP50Ms(fn: () => void, warmups = 200, runs = 400): number {
  for (let i = 0; i < warmups; i++) {
    fn();
  }
  const times: number[] = [];
  for (let i = 0; i < runs; i++) {
    const t0 = performance.now();
    fn();
    times.push(performance.now() - t0);
  }
  times.sort((a, b) => a - b);
  return Number((times[Math.floor(times.length / 2)] ?? 0).toFixed(4));
}

async function measureAsyncP50Ms(
  fn: () => Promise<unknown>,
  warmups = 40,
  runs = 200,
): Promise<number> {
  for (let i = 0; i < warmups; i++) {
    await fn();
  }
  const times: number[] = [];
  for (let i = 0; i < runs; i++) {
    const t0 = performance.now();
    await fn();
    times.push(performance.now() - t0);
  }
  times.sort((a, b) => a - b);
  return Number((times[Math.floor(times.length / 2)] ?? 0).toFixed(4));
}

// Processors that mix fast and slow cores run the same search at two speeds, depending on where the
// kernel puts this thread. Keeps this thread, and the server it starts, on the fast ones. Threads
// that already exist, such as the ones that build the index, may still use every core.
function useFastCores(): void {
  let cores: string;
  try {
    cores = fs.readFileSync("/sys/devices/cpu_core/cpus", "utf8").trim();
  } catch {
    return; // Not Linux, or all cores are the same.
  }
  const res = spawnSync("taskset", ["-cp", cores, String(process.pid)], { encoding: "utf8" });
  if (res.status !== 0) {
    console.error(`could not stay on the fast cores (${cores}): ${res.error ?? res.stderr}`);
  }
}

async function run(): Promise<void> {
  ensureReleaseNative();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "talon_bench_"));
  let daemon: ChildProcess | null = null;
  try {
    const jsonl = path.join(tmp, "corpus.jsonl");
    const rawBytes = generateProtocolV2Corpus(jsonl, numDocs);
    const rawMB = Number((rawBytes / 1048576).toFixed(2));

    const dataDir = path.join(tmp, "data");
    const idxDir = path.join(dataDir, "bench");
    const t0 = performance.now();
    const native = TalonNativeIndex.buildAndOpen(jsonl, idxDir, { threads });
    const buildSec = Number(((performance.now() - t0) / 1000).toFixed(3));
    const diskMB = Number((dirSizeBytes(idxDir) / 1048576).toFixed(2));
    useFastCores();

    const nativeQueries = {
      keyword_common_ms: measureP50Ms(() => native.search("overtime")),
      stemming_ms: measureP50Ms(() => native.search("nurses", { need_exact_total: true })),
      boolean_or_ms: measureP50Ms(() => native.search("family | leave")),
      phrase_ms: measureP50Ms(() => native.search('"paid family leave"')),
      infix_admin_ms: measureP50Ms(() =>
        native.search("@(title,code) *ueen*", { need_exact_total: true }),
      ),
      rare_term_ms: measureP50Ms(() => native.search("subpoena", { need_exact_total: true })),
      filtered_acl_ms: measureP50Ms(() =>
        native.search("handbook", {
          filter: { tenant_id: 7, status: "active", year_min: 2023 },
          need_exact_total: true,
        }),
      ),
      fuzzy_typo_ms: measureP50Ms(() => native.search("reimbursment~1")),
      snippet_ms: measureP50Ms(() =>
        native.searchStructured({
          query: { kind: "phrase", terms: ["registered", "nurse"], highlight_body: true },
          limit: 20,
        }),
      ),
    };
    native.close();

    // Start daemon against built index and measure HTTP/UDS and Hybrid read_only_live
    const httpUnix = path.join(tmp, "http.sock");
    daemon = spawn(DAEMON_BIN, ["--data-dir", dataDir, "--http", "none", "--http-unix", httpUnix], {
      stdio: ["ignore", "pipe", "pipe"],
    });
    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("daemon timeout")), 5000);
      let buf = "";
      daemon?.stdout?.on("data", (c: Buffer) => {
        buf += c.toString("utf8");
        if (buf.includes("READY")) {
          clearTimeout(timer);
          resolve();
        }
      });
    });

    const liveReader = TalonNativeIndex.openReadOnlyLive(idxDir);
    const http = new TalonHttpClient({ baseUrl: "http://localhost", unix: httpUnix });

    const transportP50Ms = {
      native_embedded_ms: nativeQueries.keyword_common_ms,
      hybrid_live_reader_ms: measureP50Ms(() => liveReader.search("overtime")),
      http_unix_ms: await measureAsyncP50Ms(() => http.search("bench", "overtime")),
    };

    liveReader.close();

    const result = {
      date: new Date().toISOString().slice(0, 10),
      docs: numDocs,
      rawMB,
      threads,
      buildSec,
      diskMB,
      nativeQueries,
      transportP50Ms,
    };

    if (writeLatest) {
      const outDir = path.join(REPO_ROOT, "bench/results");
      fs.mkdirSync(outDir, { recursive: true });
      fs.writeFileSync(path.join(outDir, "latest.json"), `${JSON.stringify(result, null, 2)}\n`);
    }
    console.log(JSON.stringify(result, null, 2));
  } finally {
    daemon?.kill("SIGTERM");
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

await run();

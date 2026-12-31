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
import { CORPUS_FIELDS, FILTERS, generateProtocolV2Corpus, PLAIN_FIELDS } from "./corpus.ts";
import {
  dirSizeBytes,
  ensureReleaseNative,
  measureAsyncP50,
  measureEach,
  measureP50,
} from "./measure.ts";

const REPO_ROOT = path.resolve(import.meta.dir, "..");
const DAEMON_BIN = path.join(REPO_ROOT, "target/release/talonsearchd");

const docsArgIdx = process.argv.indexOf("--docs");
const numDocs = docsArgIdx >= 0 ? Number(process.argv[docsArgIdx + 1]) : 50_000;
const writeLatest = process.argv.includes("--write-latest") || numDocs >= 200_000;
const threads = Math.max(1, Math.min(12, Math.floor(os.cpus().length / 2)));

const measureP50Ms = (fn: () => void, warmups = 200, runs = 400) =>
  Number(measureP50(fn, warmups, runs).toFixed(4));

/** Searches that differ in their filter only. */
function measureFilters<F>(filters: F[], search: (filter: F) => unknown) {
  const calls = filters.map((filter) => () => void search(filter));
  const { mean, slowest } = measureEach(calls, 20, 60);
  return { mean_ms: Number(mean.toFixed(4)), slowest_ms: Number(slowest.toFixed(4)) };
}

const measureAsyncP50Ms = async (fn: () => Promise<unknown>, warmups = 40, runs = 200) =>
  Number((await measureAsyncP50(fn, warmups, runs)).toFixed(4));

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
    const native = TalonNativeIndex.buildAndOpen(jsonl, idxDir, {
      schema: { fields: CORPUS_FIELDS },
      threads,
    });
    const buildSec = Number(((performance.now() - t0) / 1000).toFixed(3));
    const diskMB = Number((dirSizeBytes(idxDir) / 1048576).toFixed(2));
    const plainJsonl = path.join(tmp, "plain.jsonl");
    generateProtocolV2Corpus(plainJsonl, numDocs, { hasCustomer: false });
    const plainDir = path.join(tmp, "plain");
    const t1 = performance.now();
    const plain = TalonNativeIndex.buildAndOpen(plainJsonl, plainDir, {
      schema: { fields: PLAIN_FIELDS },
      threads,
    });
    const plainBuildSec = Number(((performance.now() - t1) / 1000).toFixed(3));
    useFastCores();

    const customer = measureFilters(FILTERS.customer, (filter) =>
      native.search("handbook", { filter, need_exact_total: true }),
    );
    const nativeQueries = {
      keyword_common_ms: measureP50Ms(() => native.search("overtime")),
      stemming_ms: measureP50Ms(() => native.search("nurses", { need_exact_total: true })),
      boolean_or_ms: measureP50Ms(() => native.search("family | leave")),
      phrase_ms: measureP50Ms(() => native.search('"paid family leave"')),
      infix_admin_ms: measureP50Ms(() =>
        native.search("@(title,code) *ueen*", { need_exact_total: true }),
      ),
      rare_term_ms: measureP50Ms(() => native.search("subpoena", { need_exact_total: true })),
      // The mean of all customers.
      filtered_acl_ms: customer.mean_ms,
      filtered_acl_slowest_ms: customer.slowest_ms,
      fuzzy_typo_ms: measureP50Ms(() => native.search("reimbursment~1")),
      snippet_ms: measureP50Ms(() =>
        native.searchStructured({
          query: { kind: "phrase", terms: ["registered", "nurse"], highlight: true },
          limit: 20,
        }),
      ),
      // Features added after v0.1.0; the older library has no row for them.
      group_by_ms: measureP50Ms(() =>
        native.search("handbook", { group_by: { field: "status", limit: 1 } }),
      ),
      disjunctive_any_ms: measureP50Ms(() =>
        native.search("handbook", {
          filter: { any: [{ status: "active", year: { min: 2024 } }, { status: "draft" }] },
          need_exact_total: true,
        }),
      ),
      disjunctive_all_ms: measureP50Ms(() =>
        native.search("handbook", {
          filter: { tenant_id: 7, all: [{ status: "active" }, { year: { min: 2023 } }] },
          need_exact_total: true,
        }),
      ),
      id_filter_ms: measureP50Ms(() =>
        native.search("handbook", {
          filter: { id: Array.from({ length: 1000 }, (_, i) => i * 37 + 1) },
          need_exact_total: true,
        }),
      ),
      scored_ids_ms: measureP50Ms(() => native.searchIds("handbook", { include_scores: true })),
    };
    native.close();
    const search = (filter: { status?: string; year?: { min: number } }) =>
      plain.search("handbook", { filter, need_exact_total: true });
    const withoutCustomer = {
      buildSec: plainBuildSec,
      diskMB: Number((dirSizeBytes(plainDir) / 1048576).toFixed(2)),
      status: measureFilters(FILTERS.status, search),
      status_and_year: measureFilters(FILTERS.status_and_year, search),
      year: measureFilters(FILTERS.year, search),
    };
    plain.close();

    // CJK character bigrams (added after v0.1.0): a small index of CJK compounds, searched by a
    // sub-term inside a compound and by bigrams crossing it. The Protocol v2 corpus is English,
    // so it has no CJK row of its own.
    const CJK_TITLES = [
      "東京タワー案内",
      "検索エンジン入門",
      "서울특별시청",
      "日本語形態素解析",
      "中文搜索引擎",
      "Rust検索エンジンv2",
      "한국어검색엔진",
      "東京スカイツリー",
    ] as const;
    const CJK_DOCS = 20_000;
    const cjkJsonl = path.join(tmp, "cjk.jsonl");
    fs.writeFileSync(
      cjkJsonl,
      `${Array.from({ length: CJK_DOCS }, (_, i) => {
        const title = CJK_TITLES[i % CJK_TITLES.length]!;
        return JSON.stringify({ id: i + 1, title, body: `${title} の説明文です` });
      }).join("\n")}\n`,
    );
    const cjkDir = path.join(tmp, "cjk");
    const tCjk = performance.now();
    const cjk = TalonNativeIndex.buildAndOpen(cjkJsonl, cjkDir, {
      schema: { fields: { title: "title", body: "text" } },
      threads,
    });
    const cjkBuildSec = Number(((performance.now() - tCjk) / 1000).toFixed(3));
    const cjkResult = {
      docs: CJK_DOCS,
      buildSec: cjkBuildSec,
      diskMB: Number((dirSizeBytes(cjkDir) / 1048576).toFixed(2)),
      bigram_ms: measureP50Ms(() => cjk.search("検索")),
      inside_ms: measureP50Ms(() => cjk.search("京タワー")),
    };
    cjk.close();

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
      withoutCustomer,
      cjk: cjkResult,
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

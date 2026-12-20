// Self-contained reproducible benchmark for TalonSearch (`bun run bench:quick` or `--docs 200000`).
// Generates a deterministic synthetic corpus, builds an index, measures disk/build/latency across
// Native FFI (embedded), Hybrid read_only_live, and HTTP/UDS daemon, and writes bench/results/latest.json.
import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { TalonHttpClient } from "../packages/talonsearch/src/http.ts";
import { TalonIpcClient } from "../packages/talonsearch/src/ipc.ts";
import { TalonNativeIndex } from "../packages/talonsearch/src/native.ts";

const REPO_ROOT = path.resolve(import.meta.dir, "..");
const LIB_PATH = path.join(
  REPO_ROOT,
  process.platform === "darwin"
    ? "target/release/libtalonsearch_ffi.dylib"
    : "target/release/libtalonsearch_ffi.so",
);
const DAEMON_BIN = path.join(REPO_ROOT, "target/release/talonsearchd");

const docsArgIdx = process.argv.indexOf("--docs");
const numDocs = docsArgIdx >= 0 ? Number(process.argv[docsArgIdx + 1]) : 50_000;
const threads = Math.max(1, Math.min(12, Math.floor(os.cpus().length / 2)));

function dirSizeBytes(dir: string): number {
  let total = 0;
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    const fp = path.join(dir, e.name);
    total += e.isDirectory() ? dirSizeBytes(fp) : fs.statSync(fp).size;
  }
  return total;
}

function measureP50Ms(fn: () => void, warmups = 20, runs = 200): number {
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
  warmups = 10,
  runs = 100,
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

function mulberry32(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function buildVocab(): string[] {
  const roots = [
    "compliance",
    "workplace",
    "schedule",
    "overtime",
    "reimbursement",
    "benefit",
    "payroll",
    "contractor",
    "credential",
    "licensure",
    "training",
    "competency",
    "clinical",
    "nursing",
    "pharmacy",
    "logistics",
    "warehouse",
    "dispatch",
    "inventory",
    "procurement",
    "invoice",
    "contract",
    "amendment",
    "addendum",
    "arbitration",
    "mediation",
    "grievance",
    "handbook",
    "onboarding",
    "offboarding",
    "orientation",
    "probation",
    "evaluation",
    "performance",
    "promotion",
    "transfer",
    "relocation",
    "sabbatical",
    "bereavement",
    "parental",
    "medical",
    "disability",
    "accommodation",
    "ergonomic",
    "safety",
    "incident",
    "reporting",
    "whistleblower",
    "confidentiality",
    "privacy",
    "security",
    "encryption",
    "retention",
    "archival",
    "audit",
    "inspection",
    "certification",
    "accreditation",
    "protocol",
    "guideline",
    "procedure",
    "directive",
    "bulletin",
    "memorandum",
    "resolution",
    "statute",
    "ordinance",
    "regulation",
    "jurisdiction",
    "municipality",
    "district",
    "regional",
    "national",
    "federal",
    "statutory",
    "mandated",
    "voluntary",
    "discretionary",
    "proportional",
    "accrual",
    "carryover",
    "payout",
    "deduction",
    "withholding",
    "exemption",
    "classification",
    "nonexempt",
    "salaried",
    "hourly",
    "differential",
    "stipend",
    "commission",
    "bonus",
    "equity",
    "vesting",
    "retirement",
    "pension",
    "annuity",
    "coverage",
    "deductible",
    "copayment",
    "enrollment",
    "eligibility",
    "dependent",
    "beneficiary",
    "provider",
    "network",
    "referral",
    "authorization",
    "telemetry",
    "diagnostics",
    "analytics",
    "forecasting",
    "budgeting",
    "allocation",
    "reconciliation",
    "settlement",
    "disbursement",
    "escrow",
    "collateral",
    "indemnity",
    "liability",
    "warranty",
  ];
  const suffixes = ["", "s", "ed", "ing", "al", "ion", "ive", "able", "ment", "ness"];
  const vocab: string[] = [];
  for (const r of roots) {
    for (const s of suffixes) {
      vocab.push(r + s);
    }
  }
  return vocab;
}

async function generateCorpus(jsonlPath: string, count: number): Promise<void> {
  const rng = mulberry32(20261220);
  const vocab = buildVocab();
  const vLen = vocab.length;
  const categories = ["policy", "handbook", "job", "law", "form", "guide", "memo"];
  const statuses = ["active", "active", "active", "archived", "draft"];
  const states = [
    "California",
    "Oregon",
    "Texas",
    "Colorado",
    "Washington",
    "New York",
    "Illinois",
    "Massachusetts",
    "Virginia",
    "Arizona",
    "Georgia",
    "Minnesota",
  ];
  const surnames = [
    "Anderson",
    "Martinez",
    "Thompson",
    "Hernandez",
    "Robinson",
    "Patel",
    "Kowalski",
    "Nakamura",
    "OConnor",
    "Alvarez",
    "Lindqvist",
    "McAllister",
  ];
  const ws = fs.createWriteStream(jsonlPath);
  const pickWord = (): string => {
    // Power-law skew (Zipf-like) across vocabulary
    const u = rng();
    const idx = Math.min(vLen - 1, Math.floor(u * u * vLen));
    return vocab[idx] ?? "policy";
  };

  for (let i = 1; i <= count; i++) {
    const cat = categories[i % categories.length] ?? "policy";
    const status = statuses[i % statuses.length] ?? "active";
    const st = states[Math.floor(rng() * states.length)] ?? "Oregon";
    const owner = surnames[Math.floor(rng() * surnames.length)] ?? "Anderson";
    const hasQueen = i % 400 === 0;
    const hasSubpoena = i % 500 === 0;
    const hasPhrase = i % 200 === 0;
    const hasNurse = i % 5 === 0;
    const wordCount = 45 + Math.floor(rng() * 55);
    const words: string[] = [];
    for (let w = 0; w < wordCount; w++) {
      words.push(pickWord());
    }
    const doc = {
      id: i,
      tenant_id: (i % 10) + 1,
      category: cat,
      status,
      year: 2020 + (i % 7),
      code: `${hasQueen ? "MCQUEEN" : "DOC"}-${2020 + (i % 7)}-${String(i).padStart(6, "0")}`,
      title: `${st} ${hasPhrase ? "Paid Family Leave" : "Employee Overtime"} ${hasNurse ? "Nursing" : "Operations"} ${cat} (${owner} #${i})`,
      body: `${st} ${cat} reviewed by ${owner} covering ${hasPhrase ? "paid family leave" : "leave scheduling"}, ${hasNurse ? "registered nurses and staffing competencies" : "expense reimbursement guidelines"}, ${hasSubpoena ? "subpoena response compliance" : "annual handbook updates"}: ${words.join(" ")}.`,
    };
    if (!ws.write(`${JSON.stringify(doc)}\n`)) {
      await new Promise<void>((resolve) => ws.once("drain", resolve));
    }
  }
  await new Promise<void>((resolve, reject) => {
    ws.on("error", reject);
    ws.on("finish", resolve);
    ws.end();
  });
}

async function run(): Promise<void> {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "talon_bench_"));
  let daemon: ChildProcess | null = null;
  try {
    const jsonl = path.join(tmp, "corpus.jsonl");
    await generateCorpus(jsonl, numDocs);
    const rawMB = Number((fs.statSync(jsonl).size / 1048576).toFixed(2));

    const dataDir = path.join(tmp, "data");
    const idxDir = path.join(dataDir, "bench");
    const t0 = performance.now();
    const native = TalonNativeIndex.buildAndOpen(LIB_PATH, jsonl, idxDir, { threads });
    const buildSec = Number(((performance.now() - t0) / 1000).toFixed(3));
    const diskMB = Number((dirSizeBytes(idxDir) / 1048576).toFixed(2));

    const nativeQueries = {
      keyword_common_ms: measureP50Ms(() => native.search("overtime")),
      stemming_ms: measureP50Ms(() => native.search("nurses", { need_exact_total: true })),
      boolean_or_ms: measureP50Ms(() => native.search("family | leave")),
      phrase_ms: measureP50Ms(() => native.search('"paid family leave"')),
      infix_admin_ms: measureP50Ms(() => native.search("@(title,code) *ueen*")),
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
          query: { kind: "phrase", terms: ["paid", "family", "leave"], highlight_body: true },
          limit: 20,
        }),
      ),
    };
    native.close();

    // Start daemon against built index and measure HTTP/UDS, IPC/UDS, and Hybrid read_only_live
    const httpUnix = path.join(tmp, "http.sock");
    const ipcUnix = path.join(tmp, "ipc.sock");
    daemon = spawn(
      DAEMON_BIN,
      ["--data-dir", dataDir, "--http", "none", "--http-unix", httpUnix, "--ipc-unix", ipcUnix],
      { stdio: ["ignore", "pipe", "pipe"] },
    );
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

    const liveReader = TalonNativeIndex.openReadOnlyLive(LIB_PATH, idxDir);
    const ipc = await TalonIpcClient.connect({ path: ipcUnix });
    const http = new TalonHttpClient({ baseUrl: "http://localhost", unix: httpUnix });

    const transportP50Ms = {
      native_embedded_ms: nativeQueries.keyword_common_ms,
      hybrid_live_reader_ms: measureP50Ms(() => liveReader.search("overtime")),
      ipc_unix_ms: await measureAsyncP50Ms(() => ipc.search("bench", "overtime")),
      http_unix_ms: await measureAsyncP50Ms(() => http.search("bench", "overtime")),
    };

    liveReader.close();
    ipc.close();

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

    const outDir = path.join(REPO_ROOT, "bench/results");
    fs.mkdirSync(outDir, { recursive: true });
    fs.writeFileSync(path.join(outDir, "latest.json"), `${JSON.stringify(result, null, 2)}\n`);
    console.log(JSON.stringify(result, null, 2));
  } finally {
    daemon?.kill("SIGTERM");
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

await run();

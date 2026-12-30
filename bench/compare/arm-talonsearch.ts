// Both ways to run it: `server` over a Unix socket, `embedded` in a process of its own.
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { TalonHttpClient } from "../../packages/talonsearch/src/http.ts";
import { TalonNativeIndex } from "../../packages/talonsearch/src/native-bun.ts";
import {
  CORPUS_JSONL,
  TYPO,
  WORK_DIR,
  forBulk,
  measureQueryTask,
  readFreshDoc,
  requireAllDocuments,
  readTreeRssMB,
  runDirectory,
  socketDirectory,
  startServer,
  stopProc,
  waitForSocket,
  timeOnceSec,
  type QueryTiming,
} from "./common.ts";
import { CORPUS_FIELDS } from "../corpus.ts";
import { readBuildInfo } from "../count.ts";
import { dirSizeBytes, dropFromCache } from "../measure.ts";
import { save } from "./finish.ts";
const RELEASE = path.resolve(import.meta.dir, "../../target/release");
const DAEMON = path.join(RELEASE, "talonsearchd");
// Named, so that no other build is taken from the environment or an installed package.
const libPath = path.join(RELEASE, "libtalonsearch_ffi.so");
const [round, kind, out] = [Number(process.argv[2]), process.argv[3]!, process.argv[4]!];
const name = `ts-${kind}-r${round}`,
  run = process.env.PHASE === "search" ? path.join(WORK_DIR, `run-${name}`) : runDirectory(name),
  idx = path.join(run, "docs"),
  saved = path.join(run, "build.json");
async function searches(
  s: (q: string, o?: any) => any,
  st: (r: any) => any,
  put: (d: any) => any,
  pid: number,
) {
  const q: Record<string, QueryTiming> = {};
  const go = async (n: string, f: () => any) => {
    q[n] = await measureQueryTask(n, async () => {
      const r = await f();
      return {
        supported: true,
        ids: r.hits.map((h: any) => h.id),
        totalHits: r.total_hits,
        sampleSnippet: r.hits[0]?.snippet ?? undefined,
      };
    });
  };
  const counted = async (n: string, text: string, o = {}) => {
    q[n] = await measureQueryTask(
      n,
      async () => ({ supported: true, ids: (await s(text, o)).hits.map((h: any) => h.id) }),
      { countFn: async () => (await s(text, { ...o, need_exact_total: true })).total_hits },
    );
  };
  await go("Q1_keyword_common", () => s("overtime"));
  await counted("Q2_stemming", "nurses");
  await go("Q3_boolean_or", () => s("family | leave"));
  await go("Q4_phrase", () => s('"paid family leave"'));
  await counted("Q5_infix_admin", "@(title,code) *ueen*");
  await counted("Q6_rare_term", "subpoena");
  await counted("Q7_filtered_acl", "handbook", {
    filter: { tenant_id: 7, status: "active", year: { min: 2023 } },
  });
  await go("Q8_typo_fuzzy", () => s(`${TYPO}~1`));
  await go("Q9_snippet", () =>
    st({
      query: { kind: "phrase", terms: ["registered", "nurse"], highlight: true },
      limit: 20,
    }),
  );
  const m = readTreeRssMB(pid);
  let seq = 0;
  const find = async (token: string): Promise<number[]> =>
    (await s(token, { limit: 5 })).hits.map((h: any) => h.id);
  forBulk(pid, put, find);
  q.Q10_live_freshness = await measureQueryTask("Q10", async () => {
    const { token, ...d } = readFreshDoc(++seq);
    await put(d);
    const ids = await find(token);
    if (ids.length !== 1 || ids[0] !== d.id) {
      throw new Error("not found");
    }
    return { supported: true, ids: [d.id], totalHits: 1 };
  });
  return { q, m };
}
function measuredVersion(): string {
  if (kind === "server") {
    const res = spawnSync(DAEMON, ["--version"], { encoding: "utf8" });
    const match = res.status === 0 ? res.stdout.trim().match(/^talonsearchd\s+(\S+)/) : null;
    if (!match?.[1]) {
      throw new Error(`cannot read version from ${DAEMON}: ${res.stderr || res.stdout}`);
    }
    return `TalonSearch ${match[1]}`;
  }
  const version = readBuildInfo(libPath).version.trim();
  if (!version) {
    throw new Error(`${libPath}: talon_build_info() returned empty version`);
  }
  return `TalonSearch ${version}`;
}
const done = (b: any, m: any, queries: any, restartSec?: number) =>
  save(out, {
    arm: `talonsearch_${kind}`,
    version: measuredVersion(),
    round,
    mode: kind,
    build: {
      totalSec: b.totalSec,
      indexDiskMB: b.mb,
      totalDiskMB: b.mb,
      peakRssMB: Math.max(b.peak, m.hwmMB),
      steadyRssMB: m.rssMB,
      ownMB: m.ownMB,
      restartSec,
    },
    queries,
  });
if (process.env.PHASE === "search") {
  const at = performance.now();
  const ix = TalonNativeIndex.open(idx, { libPath });
  const sec = Number(((performance.now() - at) / 1000).toFixed(1));
  requireAllDocuments(ix.stats().meta.doc_count);
  const { q, m } = await searches(
    (a, o) => ix.search(a, o),
    (r) => ix.searchStructured(r),
    (d) => ix.upsert(d),
    process.pid,
  );
  done(JSON.parse(fs.readFileSync(saved, "utf8")), m, q, sec);
  ix.close();
  process.exit(0);
}
const totalSec = await timeOnceSec("build", () => {
  TalonNativeIndex.buildAndOpen(CORPUS_JSONL, idx, {
    schema: { fields: CORPUS_FIELDS },
    threads: 12,
    libPath,
  }).close();
});
const b = {
  totalSec,
  mb: Number((dirSizeBytes(idx) / 1048576).toFixed(2)),
  peak: readTreeRssMB(process.pid).hwmMB,
};
fs.writeFileSync(saved, JSON.stringify(b));
if (kind === "embedded") {
  dropFromCache(run);
  const r = spawnSync(process.execPath, [import.meta.path, `${round}`, kind, out], {
    env: { ...process.env, PHASE: "search" },
    stdio: "inherit",
  });
  if (r.status !== 0) {
    throw new Error("search phase failed");
  }
} else {
  fs.unlinkSync(saved);
  dropFromCache(run);
  const sock = path.join(socketDirectory(), "s");
  const at = performance.now();
  const p = startServer(DAEMON, ["--data-dir", run, "--http", "none", "--http-unix", sock], {
    stdio: ["ignore", "ignore", "inherit"],
  });
  try {
    await waitForSocket(sock, p);
    const sec = Number(((performance.now() - at) / 1000).toFixed(1));
    const h = new TalonHttpClient({ baseUrl: "http://localhost", unix: sock });
    requireAllDocuments((await h.stats("docs")).meta.doc_count);
    const { q, m } = await searches(
      (a, o) => h.search("docs", a, o),
      (r) => h.searchStructured("docs", r),
      (d) => h.upsert("docs", d),
      p.pid!,
    );
    done(b, m, q, sec);
  } finally {
    await stopProc(p);
  }
}

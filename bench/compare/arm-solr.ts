import fs from "node:fs";
import path from "node:path";
import {
  CORPUS_JSONL,
  ENGINES,
  TYPO,
  forBulk,
  measureQueryTask,
  readFreshDoc,
  requireAllDocuments,
  readTreeRssMB,
  stopProc,
  timeOnceSec,
  waitForHttp,
  runDirectory,
  requireFreePort,
  startServer,
  type QueryTiming,
} from "./common.ts";
import { dirSizeBytes, dropFromCache } from "../measure.ts";
import { corpusBatches } from "./lines.ts";
import { load, save } from "./finish.ts";
const [round, port, out] = [Number(process.argv[2]), Number(process.argv[3]), process.argv[4]!];
const HOME = path.join(ENGINES, "solr-9.11.0");
const run = runDirectory(`solr-r${round}`);
await requireFreePort(port);
fs.mkdirSync(path.join(run, "home/docs"), { recursive: true });
fs.copyFileSync(path.join(HOME, "server/solr/solr.xml"), path.join(run, "home/solr.xml"));
fs.cpSync(
  path.join(HOME, "server/solr/configsets/_default/conf"),
  path.join(run, "home/docs/conf"),
  { recursive: true },
);
fs.writeFileSync(path.join(run, "home/docs/core.properties"), "name=docs\n");
const conf = path.join(run, "home/docs/conf/solrconfig.xml");
const x = fs.readFileSync(conf, "utf8");
const y = x.replace(/<queryResultCache[\s\S]*?\/>/, "");
if (x === y) {
  throw new Error("no queryResultCache in solrconfig.xml");
}
fs.writeFileSync(conf, y);
const start = () =>
  startServer(
    path.join(HOME, "bin/solr"),
    [
      "start",
      "-f",
      "--user-managed",
      "-p",
      `${port}`,
      "-m",
      "8g",
      "--solr-home",
      path.join(run, "home"),
    ],
    {
      stdio: "ignore",
      env: {
        ...process.env,
        SOLR_PID_DIR: run,
        SOLR_LOGS_DIR: path.join(run, "logs"),
        SOLR_JETTY_HOST: "127.0.0.1",
      },
    },
  );
let proc = start();
const base = `http://127.0.0.1:${port}/solr/docs`;
const j = async (p: string, body?: unknown): Promise<any> => {
  const r = await fetch(
    base + p,
    body === undefined
      ? {}
      : {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: typeof body === "string" ? body : JSON.stringify(body),
        },
  );
  const t = await r.text();
  if (!r.ok) {
    throw new Error(`${p}: ${t.slice(0, 500)}`);
  }
  return JSON.parse(t);
};
try {
  await waitForHttp(`${base}/admin/ping`, proc);
  const f = (name: string, type: string, o = {}) => ({
    name,
    type,
    indexed: true,
    stored: true,
    multiValued: false,
    ...o,
  });
  await j("/config", { "set-user-property": { "update.autoCreateFields": "false" } });
  await j("/schema", {
    "add-field-type": {
      name: "tri",
      class: "solr.TextField",
      analyzer: {
        tokenizer: { class: "solr.StandardTokenizerFactory" },
        filters: [
          { class: "solr.LowerCaseFilterFactory" },
          { class: "solr.NGramFilterFactory", minGramSize: "3", maxGramSize: "3" },
        ],
      },
    },
    "add-field": [
      f("tenant_id", "pint"),
      f("category", "string"),
      f("status", "string"),
      f("year", "pint"),
      f("code", "text_general"),
      f("title", "text_en"),
      f("body", "text_en"),
      f("tc", "tri", {
        stored: false,
        multiValued: true,
        omitNorms: true,
        omitTermFreqAndPositions: true,
      }),
    ],
    "add-copy-field": [
      { source: "title", dest: "tc" },
      { source: "code", dest: "tc" },
    ],
  });
  const totalSec = await timeOnceSec("build", async () => {
    await load(corpusBatches(CORPUS_JSONL, 5000), 8, async (b) => {
      await j("/update?commit=false", `[${b.join(",")}]`);
    });
    await j("/update?commit=true&waitSearcher=true", "[]");
  });
  const n = (await j("/select?q=*:*&rows=0")).response.numFound;
  requireAllDocuments(n);
  const built = readTreeRssMB(proc.pid!);
  const at = performance.now();
  await stopProc(proc);
  const mb = Number((dirSizeBytes(path.join(run, "home/docs/data/index")) / 1048576).toFixed(2));
  dropFromCache(run);
  proc = start();
  await waitForHttp(`${base}/admin/ping`, proc);
  const restartSec = Number(((performance.now() - at) / 1000).toFixed(1));
  // Solr does not stem fuzzy words, so the typo test sends the stem of the misspelled word, as Elasticsearch does by itself.
  const q: Record<string, QueryTiming> = {};
  const ed = { defType: "edismax", qf: "title^5 code^2 body", rows: "20", fl: "id" };
  // Solr always counts as many as it returns, so a smaller number changes nothing.
  const top = { minExactCount: "20" };
  const sel = (p: Record<string, string>) => j(`/select?${new URLSearchParams(p)}`);
  const run1 = async (name: string, p: Record<string, string>, exact = false) => {
    q[name] = await measureQueryTask(
      name,
      async () => {
        const r = await sel(p);
        const ids = r.response.docs.map((d: any) => Number(d.id));
        return {
          supported: true,
          ids,
          sampleSnippet: r.highlighting?.[ids[0]]?.body?.[0],
        };
      },
      exact
        ? {
            countFn: async () =>
              (await sel({ ...p, rows: "0", minExactCount: `${2 ** 31 - 1}` })).response.numFound,
          }
        : undefined,
    );
  };
  await run1("Q1_keyword_common", { ...ed, ...top, q: "overtime" });
  await run1("Q2_stemming", { ...ed, ...top, q: "nurses" }, true);
  await run1("Q3_boolean_or", { ...ed, ...top, q: "family leave", "q.op": "OR" });
  await run1("Q4_phrase", { ...ed, ...top, q: '"paid family leave"' });
  await run1("Q5_infix_admin", { ...top, q: "tc:uee AND tc:een", rows: "20", fl: "id" }, true);
  await run1("Q6_rare_term", { ...ed, ...top, q: "subpoena" }, true);
  await run1(
    "Q7_filtered_acl",
    {
      ...ed,
      ...top,
      q: "handbook",
      fq: "tenant_id:7 AND status:active AND year:[2023 TO *]",
    },
    true,
  );
  await run1("Q8_typo_fuzzy", {
    ...top,
    q: `title:reimburs~1^5 OR code:${TYPO}~1^2 OR body:reimburs~1`,
    rows: "20",
    fl: "id",
  });
  await run1("Q9_snippet", {
    ...ed,
    ...top,
    q: '"registered nurse"',
    hl: "true",
    "hl.fl": "body",
    "hl.snippets": "1",
    "hl.method": "unified",
    "hl.simple.pre": "<mark>",
    "hl.simple.post": "</mark>",
  });
  const m = readTreeRssMB(proc.pid!);
  let seq = 0;
  const find = async (token: string): Promise<number[]> => {
    const r = await sel({ ...top, q: `body:${token}`, rows: "5", fl: "id" });
    return r.response.docs.map((d: any) => Number(d.id));
  };
  const visible = "/update?softCommit=true&waitSearcher=true";
  forBulk(
    proc.pid!,
    (docs) => j("/update", docs),
    async (token) => {
      await j(visible, "[]");
      return find(token);
    },
  );
  q.Q10_live_freshness = await measureQueryTask("Q10", async () => {
    const d = readFreshDoc(++seq);
    const { token, ...doc } = d;
    await j(visible, [doc]);
    if ((await find(token)).length !== 1) {
      throw new Error("not found");
    }
    return { supported: true, ids: [d.id], totalHits: 1 };
  });
  save(out, {
    arm: "solr",
    version: "Apache Solr 9.11.0",
    round,
    mode: `heap 8g, queryResultCache off; ${n} documents`,
    build: {
      totalSec,
      indexDiskMB: mb,
      totalDiskMB: mb,
      peakRssMB: Math.max(built.hwmMB, m.hwmMB),
      steadyRssMB: m.rssMB,
      ownMB: m.ownMB,
      restartSec,
    },
    queries: q,
  });
} finally {
  await stopProc(proc);
}

// Arm: Typesense 30.2 (English stemming, infix on title+code, facets/filters, typo tolerance)
import fs from "node:fs";
import path from "node:path";
import {
  CORPUS_JSONL,
  ENGINES,
  WORK_DIR,
  loadCorpusMeta,
  localDate,
  forBulk,
  type BulkDoc,
  measureQueryTask,
  readFreshDoc,
  requireAllDocuments,
  readTreeRssMB,
  timeOnceSec,
  waitFor,
  waitForHttp,
  runDirectory,
  requireFreePort,
  startServer,
  whenDone,
  type ArmResult,
  type QueryTiming,
  stopProc,
  DOCS,
} from "./common.ts";
import { dirSizeBytes, dropFromCache } from "../measure.ts";
import { corpusBatches, corpusLines } from "./lines.ts";

const TYPESENSE_BIN = path.join(ENGINES, "typesense/typesense-server");
const API_KEY = "bench-typesense-key";

function ensureTypesenseJsonl(): string {
  // Typesense requires string `id` field
  const outPath = path.join(WORK_DIR, `c${DOCS}.typesense.jsonl`);
  if (fs.existsSync(outPath)) {
    return outPath;
  }
  const partial = `${outPath}.part`;
  const fd = fs.openSync(partial, "w");
  const buf: string[] = [];
  for (const line of corpusLines(CORPUS_JSONL)) {
    if (!line) {
      continue;
    }
    const d = JSON.parse(line);
    d.id = String(d.id);
    buf.push(JSON.stringify(d) + "\n");
    if (buf.length >= 2000) {
      fs.writeSync(fd, buf.join(""));
      buf.length = 0;
    }
  }
  if (buf.length > 0) {
    fs.writeSync(fd, buf.join(""));
  }
  fs.closeSync(fd);
  fs.renameSync(partial, outPath);
  return outPath;
}

export async function runTypesenseArm(
  round: number,
  port: number,
  outFile: string,
): Promise<ArmResult> {
  const meta = loadCorpusMeta();
  const tsJsonl = ensureTypesenseJsonl();
  // PHASE=build and PHASE=search split a long run in two. The first leaves its directory for the other.
  const phase = process.env.PHASE;
  const name = `typesense-r${round}`;
  const runDir = phase ? path.join(WORK_DIR, `run-${name}`) : runDirectory(name);
  const saved = path.join(runDir, "build.json");
  if (phase === "build") {
    fs.rmSync(runDir, { recursive: true, force: true });
  }
  fs.mkdirSync(path.join(runDir, "data"), { recursive: true });
  await requireFreePort(port);
  if (phase === "search") {
    whenDone(() => fs.rmSync(runDir, { recursive: true, force: true }));
  }

  const start = () =>
    startServer(
      TYPESENSE_BIN,
      [
        `--data-dir=${runDir}/data`,
        `--api-key=${API_KEY}`,
        `--api-address=127.0.0.1`,
        `--api-port=${port}`,
        `--enable-cors=false`,
      ],
      { stdio: "ignore" },
    );
  let proc = start();

  const base = `http://127.0.0.1:${port}`;
  const hdr = { "X-TYPESENSE-API-KEY": API_KEY };

  /** 0 while the server is not ready, which it says with status 503. */
  const documents = async (): Promise<number> => {
    const r = await fetch(`${base}/collections/docs`, { headers: hdr });
    if (!r.ok && r.status !== 503) {
      throw new Error(`typesense collection: ${r.status} ${await r.text()}`);
    }
    return r.ok ? ((await r.json()) as { num_documents: number }).num_documents : 0;
  };

  try {
    let buildSec = 0;
    let memAfterBuild = { hwmMB: 0 };
    let indexDiskMB = 0;
    let downAt = performance.now();
    await waitForHttp(`${base}/health`, proc);
    if (phase === "search") {
      ({ buildSec, memAfterBuild, indexDiskMB } = JSON.parse(fs.readFileSync(saved, "utf8")));
    } else {
      const createResp = await fetch(`${base}/collections`, {
        method: "POST",
        headers: { ...hdr, "Content-Type": "application/json" },
        body: JSON.stringify({
          name: "docs",
          fields: [
            { name: "tenant_id", type: "int32", facet: true },
            { name: "category", type: "string", facet: true },
            { name: "status", type: "string", facet: true },
            { name: "year", type: "int32", facet: true },
            { name: "code", type: "string", infix: true },
            { name: "title", type: "string", stem: true, infix: true },
            { name: "body", type: "string", stem: true },
          ],
        }),
      });
      if (!createResp.ok) {
        throw new Error(`typesense create collection failed: ${await createResp.text()}`);
      }

      buildSec = await timeOnceSec("import", async () => {
        for (const lines of corpusBatches(tsJsonl, 20_000)) {
          const body = lines.join("\n");
          const r = await fetch(
            `${base}/collections/docs/documents/import?action=create&batch_size=1000`,
            {
              // Bun gives up after 5 silent minutes, and a batch can take longer at 10 million documents.
              timeout: false,
              method: "POST",
              headers: { ...hdr, "Content-Type": "text/plain" },
              body,
            },
          );
          if (!r.ok) {
            throw new Error(`typesense import failed: ${await r.text()}`);
          }
          // One line for each document. The status is 200 even when some were rejected.
          const answer = await r.text();
          if (answer.includes('"success":false')) {
            const line = answer.split("\n").find((l) => l.includes('"success":false'))!;
            throw new Error(`typesense rejected a document: ${line.slice(0, 500)}`);
          }
        }
      });
      requireAllDocuments(await documents());
      memAfterBuild = readTreeRssMB(proc.pid!);
      indexDiskMB = Number((dirSizeBytes(path.join(runDir, "data")) / 1048576).toFixed(2));

      downAt = performance.now();
      await stopProc(proc);
      if (phase === "build") {
        fs.writeFileSync(saved, JSON.stringify({ buildSec, memAfterBuild, indexDiskMB }));
        dropFromCache(runDir);
        return undefined as never;
      }
      dropFromCache(runDir);
      proc = start();
      await waitForHttp(`${base}/health`, proc);
    }
    await waitFor("every document", proc, async () => (await documents()) === DOCS, 200);
    const restartSec = Number(((performance.now() - downAt) / 1000).toFixed(1));

    async function searchTs(params: Record<string, string>) {
      // IDs only, as every other engine is asked for. The default is the whole document with highlights.
      const qs = new URLSearchParams({
        include_fields: "id",
        highlight_fields: "none",
        highlight_full_fields: "none",
        ...params,
      });
      const r = await fetch(`${base}/collections/docs/documents/search?${qs.toString()}`, {
        headers: hdr,
      });
      if (!r.ok) {
        throw new Error(`typesense search failed: ${await r.text()}`);
      }
      return (await r.json()) as {
        found: number;
        hits: Array<{ document: { id: string }; highlight?: { body?: { snippet?: string } } }>;
      };
    }

    const queries: Record<string, QueryTiming> = {};
    queries.Q1_keyword_common = await measureQueryTask("Q1_keyword_common", async () => {
      const j = await searchTs({
        q: "overtime",
        query_by: "title,code,body",
        query_by_weights: "5,2,1",
        num_typos: "0",
        per_page: "20",
      });
      return { supported: true, ids: j.hits.map((h) => Number(h.document.id)), totalHits: j.found };
    });
    queries.Q2_stemming = await measureQueryTask("Q2_stemming", async () => {
      const j = await searchTs({
        q: "nurses",
        query_by: "title,code,body",
        query_by_weights: "5,2,1",
        num_typos: "0",
        per_page: "20",
      });
      return { supported: true, ids: j.hits.map((h) => Number(h.document.id)), totalHits: j.found };
    });
    queries.Q3_boolean_or = await measureQueryTask("Q3_boolean_or", async () => {
      const j = await searchTs({
        q: "family leave",
        query_by: "title,code,body",
        query_by_weights: "5,2,1",
        num_typos: "0",
        drop_tokens_threshold: "1000000",
        per_page: "20",
      });
      return { supported: true, ids: j.hits.map((h) => Number(h.document.id)), totalHits: j.found };
    });
    queries.Q4_phrase = await measureQueryTask("Q4_phrase", async () => {
      const j = await searchTs({
        q: '"paid family leave"',
        query_by: "title,code,body",
        query_by_weights: "5,2,1",
        num_typos: "0",
        per_page: "20",
      });
      return {
        supported: j.hits.length > 0,
        ids: j.hits.map((h) => Number(h.document.id)),
        totalHits: j.found,
        note:
          j.hits.length === 0
            ? "0 hits: Typesense 30.2 quoted exact phrase conflicts with stem:true fields"
            : undefined,
      };
    });
    queries.Q5_infix_admin = await measureQueryTask("Q5_infix_admin", async () => {
      const j = await searchTs({
        q: "ueen",
        query_by: "title,code",
        infix: "always,always",
        num_typos: "0",
        per_page: "20",
      });
      return { supported: true, ids: j.hits.map((h) => Number(h.document.id)), totalHits: j.found };
    });
    queries.Q6_rare_term = await measureQueryTask("Q6_rare_term", async () => {
      const j = await searchTs({
        q: "subpoena",
        query_by: "title,code,body",
        num_typos: "0",
        per_page: "20",
      });
      return { supported: true, ids: j.hits.map((h) => Number(h.document.id)), totalHits: j.found };
    });
    queries.Q7_filtered_acl = await measureQueryTask("Q7_filtered_acl", async () => {
      const j = await searchTs({
        q: "handbook",
        query_by: "title,code,body",
        filter_by: "tenant_id:=7 && status:=active && year:>=2023",
        num_typos: "0",
        per_page: "20",
      });
      return { supported: true, ids: j.hits.map((h) => Number(h.document.id)), totalHits: j.found };
    });
    queries.Q8_typo_fuzzy = await measureQueryTask("Q8_typo_fuzzy", async () => {
      const j = await searchTs({
        q: "reimbursment",
        query_by: "title,code,body",
        num_typos: "1",
        per_page: "20",
      });
      return {
        supported: j.hits.length > 0,
        ids: j.hits.map((h) => Number(h.document.id)),
        totalHits: j.found,
      };
    });
    queries.Q9_snippet = await measureQueryTask("Q9_snippet", async () => {
      const j = await searchTs({
        q: "registered nurse",
        query_by: "body",
        num_typos: "0",
        drop_tokens_threshold: "0",
        highlight_fields: "body",
        highlight_start_tag: "<mark>",
        highlight_end_tag: "</mark>",
        per_page: "20",
      });
      return {
        supported: j.hits.length > 0,
        ids: j.hits.map((h) => Number(h.document.id)),
        totalHits: j.found,
        sampleSnippet: j.hits[0]?.highlight?.body?.snippet,
        note: "unquoted AND (quoted phrase returns 0 hits with stem:true)",
      };
    });

    // Q10: Live write -> immediately searchable
    // Before the writes, because a fast engine makes many more of them in the same time.
    const memEnd = readTreeRssMB(proc.pid!);
    let seq = 0;
    const find = async (token: string) => {
      const j = await searchTs({
        q: token,
        query_by: "title,body",
        num_typos: "0",
        per_page: "5",
      });
      return j.hits.map((h) => Number(h.document.id));
    };
    const writeMany = async (docs: BulkDoc[]) => {
      const body = docs.map((d) => JSON.stringify({ ...d, id: String(d.id) })).join("\n");
      const r = await fetch(
        `${base}/collections/docs/documents/import?action=create&batch_size=1000`,
        { method: "POST", headers: { ...hdr, "Content-Type": "text/plain" }, body },
      );
      const t = await r.text();
      if (!r.ok || t.includes('"success":false')) {
        throw new Error(`typesense bulk write failed: ${t.slice(0, 300)}`);
      }
    };
    forBulk(proc.pid!, writeMany, find);
    queries.Q10_live_freshness = await measureQueryTask("Q10_live_freshness", async () => {
      seq++;
      const d = readFreshDoc(seq);
      const wr = await fetch(`${base}/collections/docs/documents`, {
        method: "POST",
        headers: { ...hdr, "Content-Type": "application/json" },
        body: JSON.stringify({ ...d, id: String(d.id) }),
      });
      if (!wr.ok) {
        throw new Error(`typesense write failed: ${await wr.text()}`);
      }
      await wr.text();
      const ids = await find(d.token);
      if (ids.length !== 1 || ids[0] !== d.id) {
        throw new Error(`typesense freshness mismatch for ${d.token}: ${JSON.stringify(ids)}`);
      }
      return { supported: true, ids: [d.id], totalHits: 1 };
    });

    const result: ArmResult = {
      arm: "typesense",
      version: "Typesense 30.2",
      round,
      date: localDate(),
      mode: "in-memory index + RocksDB persistence (stem=true, infix=true on title+code, facets on ACL fields)",
      corpusSha256: meta.jsonlSha256,
      docCount: meta.docCount,
      build: {
        totalSec: buildSec,
        indexDiskMB,
        totalDiskMB: indexDiskMB,
        peakRssMB: Math.max(memAfterBuild.hwmMB, memEnd.hwmMB),
        steadyRssMB: memEnd.rssMB,
        ownMB: memEnd.ownMB,
        restartSec,
      },
      queries,
      notes: [
        "External search daemon (all indexes live in RAM; requires external sync pipeline from DB).",
      ],
    };
    fs.writeFileSync(outFile, JSON.stringify(result, null, 2) + "\n");
    console.log(
      JSON.stringify({
        arm: result.arm,
        round,
        build: result.build,
        qSummary: Object.fromEntries(
          Object.entries(queries).map(([k, v]) => [
            k,
            { ok: v.supported, hits: v.verifiedHits, total: v.totalHits, p50: v.p50Ms },
          ]),
        ),
      }),
    );
    return result;
  } finally {
    await stopProc(proc);
  }
}

if (import.meta.main) {
  const round = Number(process.argv[2] ?? 1);
  const port = Number(process.argv[3] ?? 18108);
  const outFile = process.argv[4]!;
  await runTypesenseArm(round, port, outFile);
}

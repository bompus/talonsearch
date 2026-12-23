// Arm: Meilisearch 1.60.2 (newest stable Dec 2026 release)
import fs from "node:fs";
import path from "node:path";
import {
  CORPUS_JSONL,
  ENGINES,
  dirSizeBytes,
  loadCorpusMeta,
  measureQueryTask,
  readFreshDoc,
  readTreeRssMB,
  timeOnceSec,
  waitForHttp,
  runDirectory,
  requireFreePort,
  startServer,
  type ArmResult,
  type QueryTiming,
  stopProc,
  dropFromCache,
} from "./common.ts";
import { corpusBatches } from "./lines.ts";

const MEILI_BIN = path.join(ENGINES, "meilisearch/meilisearch");
const CONTAINS = "title CONTAINS ueen OR code CONTAINS ueen";
const ACL = 'tenant_id = 7 AND status = "active" AND year >= 2023';
const MASTER_KEY = "bench-meilisearch-master-key-123456";

export async function runMeilisearchArm(
  round: number,
  port: number,
  outFile: string,
): Promise<ArmResult> {
  const meta = loadCorpusMeta();
  const runDir = runDirectory(`meilisearch-r${round}`);
  fs.mkdirSync(path.join(runDir, "data"));
  await requireFreePort(port);

  const start = () =>
    startServer(
      MEILI_BIN,
      [
        `--db-path=${runDir}/data`,
        `--http-addr=127.0.0.1:${port}`,
        `--master-key=${MASTER_KEY}`,
        `--env=production`,
        `--no-analytics`,
        `--max-indexing-memory=21GiB`,
        `--http-payload-size-limit=1GiB`,
        `--experimental-contains-filter`,
      ],
      { stdio: "ignore", cwd: runDir },
    );
  let proc = start();

  const base = `http://127.0.0.1:${port}`;
  const hdr = { Authorization: `Bearer ${MASTER_KEY}` };

  async function waitTask(taskUid: number): Promise<void> {
    for (;;) {
      const r = await fetch(`${base}/tasks/${taskUid}`, { headers: hdr });
      const j = (await r.json()) as { status: string; error?: unknown };
      if (j.status === "succeeded") {
        return;
      }
      if (j.status === "failed" || j.status === "canceled") {
        throw new Error(`Meilisearch task ${taskUid} ${j.status}: ${JSON.stringify(j.error)}`);
      }
      await Bun.sleep(15);
    }
  }

  try {
    await waitForHttp(`${base}/health`, proc);

    // Create index + configure settings
    const rCreate = await fetch(`${base}/indexes`, {
      method: "POST",
      headers: { ...hdr, "Content-Type": "application/json" },
      body: JSON.stringify({ uid: "docs", primaryKey: "id" }),
    });
    const tCreate = (await rCreate.json()) as { taskUid: number };
    await waitTask(tCreate.taskUid);

    const rSet = await fetch(`${base}/indexes/docs/settings`, {
      method: "PATCH",
      headers: { ...hdr, "Content-Type": "application/json" },
      body: JSON.stringify({
        searchableAttributes: ["title", "code", "body"],
        filterableAttributes: ["tenant_id", "status", "year", "title", "code"],
        localizedAttributes: [{ attributePatterns: ["title", "body"], locales: ["eng"] }],
      }),
    });
    const tSet = (await rSet.json()) as { taskUid: number };
    await waitTask(tSet.taskUid);

    const buildSec = await timeOnceSec("import", async () => {
      let lastTaskUid = -1;
      for (const lines of corpusBatches(CORPUS_JSONL, 50_000)) {
        const body = lines.join("\n");
        const r = await fetch(`${base}/indexes/docs/documents`, {
          method: "POST",
          headers: { ...hdr, "Content-Type": "application/x-ndjson" },
          body,
        });
        if (!r.ok) {
          throw new Error(`meilisearch upload failed: ${await r.text()}`);
        }
        const j = (await r.json()) as { taskUid: number };
        lastTaskUid = j.taskUid;
      }
      if (lastTaskUid >= 0) {
        await waitTask(lastTaskUid);
      }
    });
    const memAfterBuild = readTreeRssMB(proc.pid!);
    const indexDiskMB = Number((dirSizeBytes(path.join(runDir, "data")) / 1048576).toFixed(2));

    const downAt = performance.now();
    await stopProc(proc);
    dropFromCache(runDir);
    proc = start();
    await waitForHttp(`${base}/health`, proc);
    const restartSec = Number(((performance.now() - downAt) / 1000).toFixed(1));

    async function searchMeili(payload: Record<string, unknown>) {
      const r = await fetch(`${base}/indexes/docs/search`, {
        method: "POST",
        headers: { ...hdr, "Content-Type": "application/json" },
        // IDs only, as every other engine is asked for. The default is the whole document.
        body: JSON.stringify({ attributesToRetrieve: ["id"], ...payload }),
      });
      if (!r.ok) {
        throw new Error(`meilisearch search failed: ${await r.text()}`);
      }
      return (await r.json()) as {
        estimatedTotalHits?: number;
        totalHits?: number;
        hits: Array<{ id: number; _formatted?: { body?: string } }>;
      };
    }

    const count = (q: string, filter?: string) => ({
      countFn: async () =>
        (await searchMeili({ q, filter, matchingStrategy: "all", hitsPerPage: 1, page: 1 }))
          .totalHits ?? 0,
    });
    const queries: Record<string, QueryTiming> = {};
    queries.Q1_keyword_common = await measureQueryTask("Q1_keyword_common", async () => {
      const j = await searchMeili({ q: "overtime", limit: 20 });
      return { supported: true, ids: j.hits.map((h) => h.id), totalHits: j.estimatedTotalHits };
    });
    queries.Q2_stemming = await measureQueryTask(
      "Q2_stemming",
      async () => {
        const j = await searchMeili({ q: "nurses", limit: 20, matchingStrategy: "all" });
        return { supported: true, ids: j.hits.map((h) => h.id) };
      },
      count("nurses"),
    );
    queries.Q3_boolean_or = await measureQueryTask("Q3_boolean_or", async () => {
      const j = await searchMeili({ q: "family leave", limit: 20, matchingStrategy: "frequency" });
      return { supported: true, ids: j.hits.map((h) => h.id), totalHits: j.estimatedTotalHits };
    });
    queries.Q4_phrase = await measureQueryTask("Q4_phrase", async () => {
      const j = await searchMeili({ q: '"paid family leave"', limit: 20 });
      return { supported: true, ids: j.hits.map((h) => h.id), totalHits: j.estimatedTotalHits };
    });
    queries.Q5_infix_admin = await measureQueryTask(
      "Q5_infix_admin",
      async () => {
        const j = await searchMeili({ q: "", filter: CONTAINS, limit: 20 });
        return {
          supported: j.hits.length > 0,
          ids: j.hits.map((h) => h.id),
          totalHits: j.estimatedTotalHits,
        };
      },
      count("", CONTAINS),
    );
    queries.Q6_rare_term = await measureQueryTask(
      "Q6_rare_term",
      async () => {
        const j = await searchMeili({ q: "subpoena", limit: 20 });
        return { supported: true, ids: j.hits.map((h) => h.id) };
      },
      count("subpoena"),
    );
    queries.Q7_filtered_acl = await measureQueryTask(
      "Q7_filtered_acl",
      async () => {
        const j = await searchMeili({
          q: "handbook",
          filter: ACL,
          limit: 20,
        });
        return { supported: true, ids: j.hits.map((h) => h.id) };
      },
      count("handbook", ACL),
    );
    queries.Q8_typo_fuzzy = await measureQueryTask("Q8_typo_fuzzy", async () => {
      const j = await searchMeili({ q: "reimbursment", limit: 20 });
      return {
        supported: j.hits.length > 0,
        ids: j.hits.map((h) => h.id),
        totalHits: j.estimatedTotalHits,
      };
    });
    queries.Q9_snippet = await measureQueryTask("Q9_snippet", async () => {
      const j = await searchMeili({
        q: '"registered nurse"',
        attributesToCrop: ["body"],
        cropLength: 24,
        attributesToHighlight: ["body"],
        highlightPreTag: "<mark>",
        highlightPostTag: "</mark>",
        limit: 20,
      });
      return {
        supported: true,
        ids: j.hits.map((h) => h.id),
        totalHits: j.estimatedTotalHits,
        sampleSnippet: j.hits[0]?._formatted?.body,
      };
    });

    // Q10: Live write -> wait async task -> immediately searchable
    // Before the writes, because a fast engine makes many more of them in the same time.
    const memEnd = readTreeRssMB(proc.pid!);
    let seq = 0;
    queries.Q10_live_freshness = await measureQueryTask("Q10_live_freshness", async () => {
      seq++;
      const d = readFreshDoc(seq);
      const wr = await fetch(`${base}/indexes/docs/documents`, {
        method: "POST",
        headers: { ...hdr, "Content-Type": "application/json" },
        body: JSON.stringify([d]),
      });
      if (!wr.ok) {
        throw new Error(`meilisearch write failed: ${await wr.text()}`);
      }
      const tj = (await wr.json()) as { taskUid: number };
      await waitTask(tj.taskUid);
      const j = await searchMeili({ q: d.token, limit: 5 });
      if (j.hits.length !== 1 || j.hits[0]!.id !== d.id) {
        throw new Error(`meilisearch freshness mismatch for ${d.token}: ${JSON.stringify(j)}`);
      }
      return { supported: true, ids: [d.id], totalHits: 1 };
    });

    const result: ArmResult = {
      arm: "meilisearch",
      version: "Meilisearch 1.60.2",
      round,
      mode: "LMDB index (localizedAttributes eng, filterable ACL attrs, title and code for CONTAINS, async task queue)",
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
        "External search daemon (LMDB mmap; async task queue requires polling for write visibility).",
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
  const port = Number(process.argv[3] ?? 17700);
  const outFile = process.argv[4]!;
  await runMeilisearchArm(round, port, outFile);
}

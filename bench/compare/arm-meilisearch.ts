// Arm: Meilisearch 1.60.2 (newest stable Dec 2026 release)
import fs from "node:fs";
import path from "node:path";
import {
  CORPUS_JSONL,
  ENGINES,
  loadCorpusMeta,
  localDate,
  forBulk,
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
  type ArmResult,
  type QueryTiming,
  stopProc,
} from "./common.ts";
import { dirSizeBytes, dropFromCache } from "../measure.ts";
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

  async function ok(r: Response): Promise<any> {
    if (!r.ok) {
      throw new Error(`Meilisearch ${new URL(r.url).pathname}: ${r.status} ${await r.text()}`);
    }
    return r.json();
  }

  /** Waits for the task that a write was given. */
  async function waitTask(task: { taskUid: number }): Promise<void> {
    const what = `Meilisearch task ${task.taskUid}`;
    const isDone = async () => {
      const j = await ok(await fetch(`${base}/tasks/${task.taskUid}`, { headers: hdr }));
      if (j.status === "failed" || j.status === "canceled") {
        throw new Error(`${what} ${j.status}: ${JSON.stringify(j.error)}`);
      }
      return j.status === "succeeded";
    };
    await waitFor(what, proc, isDone, 15);
  }

  try {
    await waitForHttp(`${base}/health`, proc);

    // Create index + configure settings
    const rCreate = await fetch(`${base}/indexes`, {
      method: "POST",
      headers: { ...hdr, "Content-Type": "application/json" },
      body: JSON.stringify({ uid: "docs", primaryKey: "id" }),
    });
    await waitTask(await ok(rCreate));

    const rSet = await fetch(`${base}/indexes/docs/settings`, {
      method: "PATCH",
      headers: { ...hdr, "Content-Type": "application/json" },
      body: JSON.stringify({
        searchableAttributes: ["title", "code", "body"],
        filterableAttributes: ["tenant_id", "status", "year", "title", "code"],
        localizedAttributes: [{ attributePatterns: ["title", "body"], locales: ["eng"] }],
      }),
    });
    await waitTask(await ok(rSet));

    const buildSec = await timeOnceSec("import", async () => {
      const tasks: { taskUid: number }[] = [];
      for (const lines of corpusBatches(CORPUS_JSONL, 50_000)) {
        const body = lines.join("\n");
        const r = await fetch(`${base}/indexes/docs/documents`, {
          method: "POST",
          headers: { ...hdr, "Content-Type": "application/x-ndjson" },
          body,
        });
        tasks.push(await ok(r));
      }
      for (const task of tasks) {
        await waitTask(task);
      }
    });
    const stats = await ok(await fetch(`${base}/indexes/docs/stats`, { headers: hdr }));
    requireAllDocuments(stats.numberOfDocuments);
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
      return (await ok(r)) as {
        totalHits?: number;
        hits: Array<{ id: number; _formatted?: { body?: string } }>;
      };
    }

    // A search counts 1,000 matches at most, so that number is not exact.
    const count = (q: string, filter?: string) => ({
      countFn: async () => {
        const all = { q, filter, matchingStrategy: "all", hitsPerPage: 1, page: 1 };
        const { totalHits } = await searchMeili(all);
        return totalHits === 1000 ? undefined : totalHits;
      },
    });
    // Fetching documents by a filter has no such limit.
    const countFiltered = async () => {
      const r = await fetch(`${base}/indexes/docs/documents/fetch`, {
        method: "POST",
        headers: { ...hdr, "Content-Type": "application/json" },
        body: JSON.stringify({ filter: CONTAINS, fields: ["id"], limit: 1 }),
      });
      return (await ok(r)).total;
    };
    const queries: Record<string, QueryTiming> = {};
    queries.Q1_keyword_common = await measureQueryTask("Q1_keyword_common", async () => {
      const j = await searchMeili({ q: "overtime", limit: 20 });
      return { supported: true, ids: j.hits.map((h) => h.id) };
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
      return { supported: true, ids: j.hits.map((h) => h.id) };
    });
    queries.Q4_phrase = await measureQueryTask("Q4_phrase", async () => {
      const j = await searchMeili({ q: '"paid family leave"', limit: 20 });
      return { supported: true, ids: j.hits.map((h) => h.id) };
    });
    queries.Q5_infix_admin = await measureQueryTask(
      "Q5_infix_admin",
      async () => {
        const j = await searchMeili({ q: "", filter: CONTAINS, limit: 20 });
        return {
          supported: j.hits.length > 0,
          ids: j.hits.map((h) => h.id),
        };
      },
      { countFn: countFiltered },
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
        sampleSnippet: j.hits[0]?._formatted?.body,
      };
    });

    // Q10: Live write -> wait async task -> immediately searchable
    // Before the writes, because a fast engine makes many more of them in the same time.
    const memEnd = readTreeRssMB(proc.pid!);
    let seq = 0;
    const bulkTasks: { taskUid: number }[] = [];
    const find = async (token: string) =>
      (await searchMeili({ q: token, limit: 5 })).hits.map((h) => h.id);
    forBulk(
      proc.pid!,
      async (docs) => {
        const body = docs.map((d) => JSON.stringify(d)).join("\n");
        const wr = await fetch(`${base}/indexes/docs/documents`, {
          method: "POST",
          headers: { ...hdr, "Content-Type": "application/x-ndjson" },
          body,
        });
        bulkTasks.push(await ok(wr));
      },
      // Tasks are done in the order of the writes.
      async (token) => {
        await waitTask(bulkTasks.at(-1)!);
        return find(token);
      },
      async () => {
        for (const task of bulkTasks) {
          await waitTask(task);
        }
      },
    );
    queries.Q10_live_freshness = await measureQueryTask("Q10_live_freshness", async () => {
      seq++;
      const d = readFreshDoc(seq);
      const wr = await fetch(`${base}/indexes/docs/documents`, {
        method: "POST",
        headers: { ...hdr, "Content-Type": "application/json" },
        body: JSON.stringify([d]),
      });
      await waitTask(await ok(wr));
      const ids = await find(d.token);
      if (ids.length !== 1 || ids[0] !== d.id) {
        throw new Error(`meilisearch freshness mismatch for ${d.token}: ${JSON.stringify(ids)}`);
      }
      return { supported: true, ids: [d.id], totalHits: 1 };
    });

    const result: ArmResult = {
      arm: "meilisearch",
      version: "Meilisearch 1.60.2",
      round,
      date: localDate(),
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

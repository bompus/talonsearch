// Arm: Manticore Search 32.1.3 (RT table with stem_en, min_infix_len=2, expand_keywords=1, MySQL41 proto)
import mysql from "mysql2/promise";
import fs from "node:fs";
import path from "node:path";
import {
  CORPUS_JSONL,
  ENGINES,
  loadCorpusMeta,
  localDate,
  forBulk,
  type BulkDoc,
  measureQueryTask,
  readFreshDoc,
  requireAllDocuments,
  readTreeRssMB,
  timeOnceSec,
  waitForSocket,
  runDirectory,
  socketDirectory,
  startServer,
  requireFreePort,
  type ArmResult,
  type QueryTiming,
  stopProc,
} from "./common.ts";
import { dirSizeBytes, dropFromCache } from "../measure.ts";
import { corpusBatches } from "./lines.ts";
import { load } from "./finish.ts";

const USR = path.join(ENGINES, "manticore/usr"),
  MANTICORE_BIN = path.join(USR, "bin/searchd");

export async function runManticoreArm(
  round: number,
  httpPort: number,
  outFile: string,
): Promise<ArmResult> {
  const meta = loadCorpusMeta();
  const runDir = runDirectory(`manticore-r${round}`);
  fs.mkdirSync(path.join(runDir, "data"));
  const socketPath = path.join(socketDirectory(), "s");
  await requireFreePort(httpPort);

  const confPath = path.join(runDir, "manticore.conf");
  fs.writeFileSync(
    confPath,
    `searchd {
  listen = ${socketPath}:mysql41
  listen = 127.0.0.1:${httpPort}:http
  log = ${runDir}/searchd.log
  pid_file = ${runDir}/searchd.pid
  data_dir = ${runDir}/data
  binlog_path = ${runDir}/data
  network_timeout = 30
  buddy_path = ${USR}/bin/manticore-executor -n ${USR}/share/manticore/modules/manticore-buddy/src/main.php --disable-telemetry
}
`,
  );

  const start = () =>
    startServer(MANTICORE_BIN, ["-c", confPath, "--nodetach"], {
      stdio: "ignore",
      env: {
        ...process.env,
        MANTICORE_TELEMETRY: "0",
        TELEMETRY: "0",
        FULL_SHARE_DIR: `${USR}/share/manticore`,
      },
    });
  // The typo search is in a second program that the server starts.
  const buddy = async (starts: number) => {
    for (
      let i = 0;
      fs.readFileSync(`${runDir}/searchd.log`, "utf8").split("[BUDDY] started").length <= starts;
      i++
    ) {
      if (i > 300) {
        throw new Error("Buddy did not start");
      }
      await Bun.sleep(100);
    }
  };
  const connect = () => mysql.createConnection({ socketPath, database: "Manticore" });
  let proc = start();
  let conn: mysql.Connection | null = null;
  try {
    await waitForSocket(socketPath, proc);
    conn = await connect();
    await buddy(1);
    const q = async <T = Record<string, unknown>>(s: string): Promise<T[]> => {
      const [rows] = await conn!.query(s);
      return rows as T[];
    };

    await q(`
      CREATE TABLE docs (
        title text indexed stored,
        code text indexed stored,
        body text indexed stored,
        tenant_id uint,
        status string attribute,
        year uint
      )
      morphology='stem_en'
      min_infix_len='2'
      expand_keywords='1'
      rt_mem_limit='512M'
    `);

    const esc = (s: string) => s.replace(/\\/g, "\\\\").replace(/'/g, "\\'");

    const buildSec = await timeOnceSec("ingest", async () => {
      const clients = await Promise.all(Array.from({ length: 8 }, connect));
      await load(corpusBatches(CORPUS_JSONL, 1000), clients.length, async (lines, client) => {
        const rows = lines.map((line) => {
          const d = JSON.parse(line);
          return `(${d.id},'${esc(d.title)}','${esc(d.code)}','${esc(d.body)}',${d.tenant_id},'${d.status}',${d.year})`;
        });
        await clients[client]!.query(
          `INSERT INTO docs (id,title,code,body,tenant_id,status,year) VALUES ${rows.join(",")}`,
        );
      });
      await Promise.all(clients.map((c) => c.end()));
      await q("FLUSH RAMCHUNK docs");
    });
    const memAfterBuild = readTreeRssMB(proc.pid!);
    const indexDiskMB = Number((dirSizeBytes(path.join(runDir, "data")) / 1048576).toFixed(2));

    requireAllDocuments(Number((await q<{ c: number }>("SELECT COUNT(*) AS c FROM docs"))[0]?.c));

    const downAt = performance.now();
    await conn.end();
    await stopProc(proc);
    dropFromCache(runDir);
    proc = start();
    await waitForSocket(socketPath, proc);
    conn = await connect();
    await buddy(2);
    const restartSec = Number(((performance.now() - downAt) / 1000).toFixed(1));

    const queries: Record<string, QueryTiming> = {};
    queries.Q1_keyword_common = await measureQueryTask("Q1_keyword_common", async () => {
      const rows = await q<{ id: number }>(
        "SELECT id FROM docs WHERE MATCH('overtime') LIMIT 20 OPTION ranker=bm25",
      );
      return { supported: true, ids: rows.map((r) => Number(r.id)) };
    });
    queries.Q2_stemming = await measureQueryTask(
      "Q2_stemming",
      async () => ({
        supported: true,
        ids: (
          await q<{ id: number }>(
            "SELECT id FROM docs WHERE MATCH('nurses') LIMIT 20 OPTION ranker=bm25",
          )
        ).map((r) => Number(r.id)),
      }),
      {
        countFn: async () =>
          Number((await q<{ Value: string }>("SHOW META LIKE 'total_found'"))[0]?.Value ?? 0),
      },
    );
    queries.Q3_boolean_or = await measureQueryTask("Q3_boolean_or", async () => {
      const rows = await q<{ id: number }>(
        "SELECT id FROM docs WHERE MATCH('family | leave') LIMIT 20 OPTION ranker=bm25",
      );
      return { supported: true, ids: rows.map((r) => Number(r.id)) };
    });
    queries.Q4_phrase = await measureQueryTask("Q4_phrase", async () => {
      const rows = await q<{ id: number }>(
        `SELECT id FROM docs WHERE MATCH('"paid family leave"') LIMIT 20 OPTION ranker=bm25`,
      );
      return { supported: true, ids: rows.map((r) => Number(r.id)) };
    });
    queries.Q5_infix_admin = await measureQueryTask(
      "Q5_infix_admin",
      async () => ({
        supported: true,
        ids: (
          await q<{ id: number }>(
            "SELECT id FROM docs WHERE MATCH('@(title,code) *ueen*') LIMIT 20",
          )
        ).map((r) => Number(r.id)),
      }),
      {
        countFn: async () =>
          Number((await q<{ Value: string }>("SHOW META LIKE 'total_found'"))[0]?.Value ?? 0),
      },
    );
    queries.Q6_rare_term = await measureQueryTask(
      "Q6_rare_term",
      async () => ({
        supported: true,
        ids: (
          await q<{ id: number }>(
            "SELECT id FROM docs WHERE MATCH('subpoena') LIMIT 20 OPTION ranker=bm25",
          )
        ).map((r) => Number(r.id)),
      }),
      {
        countFn: async () =>
          Number((await q<{ Value: string }>("SHOW META LIKE 'total_found'"))[0]?.Value ?? 0),
      },
    );
    queries.Q7_filtered_acl = await measureQueryTask(
      "Q7_filtered_acl",
      async () => ({
        supported: true,
        ids: (
          await q<{ id: number }>(
            "SELECT id FROM docs WHERE MATCH('handbook') AND tenant_id = 7 AND status = 'active' AND year >= 2023 LIMIT 20 OPTION ranker=bm25",
          )
        ).map((r) => Number(r.id)),
      }),
      {
        countFn: async () =>
          Number((await q<{ Value: string }>("SHOW META LIKE 'total_found'"))[0]?.Value ?? 0),
      },
    );
    const fuzzy =
      "SELECT id FROM docs WHERE MATCH('reimbursment') LIMIT 20 OPTION fuzzy=1, distance=1";
    queries.Q8_typo_fuzzy = await measureQueryTask(
      "Q8_typo_fuzzy",
      async () => ({
        supported: true,
        ids: (await q<{ id: number }>(fuzzy)).map((r) => Number(r.id)),
      }),
      {
        countFn: async () => {
          await q(fuzzy);
          return Number(
            (await q<{ Value: string }>("SHOW META LIKE 'total_found'"))[0]?.Value ?? 0,
          );
        },
      },
    );
    queries.Q9_snippet = await measureQueryTask("Q9_snippet", async () => {
      const rows = await q<{ id: number; snip: string }>(
        `SELECT id, HIGHLIGHT({before_match='<mark>', after_match='</mark>'}, 'body') AS snip FROM docs WHERE MATCH('"registered nurse"') LIMIT 20 OPTION ranker=bm25`,
      );
      return {
        supported: true,
        ids: rows.map((r) => Number(r.id)),
        sampleSnippet: rows[0]?.snip,
      };
    });

    // Before the writes, because a fast engine makes many more of them in the same time.
    const memEnd = readTreeRssMB(proc.pid!);
    let seq = 0;
    const find = async (token: string) =>
      (await q<{ id: number }>(`SELECT id FROM docs WHERE MATCH('${token}') LIMIT 5`)).map((r) =>
        Number(r.id),
      );
    const writeMany = (docs: BulkDoc[]) =>
      q(
        `INSERT INTO docs (id,title,code,body,tenant_id,status,year) VALUES ${docs.map((d) => `(${d.id},'${esc(d.title)}','${esc(d.code)}','${esc(d.body)}',${d.tenant_id},'${d.status}',${d.year})`).join(",")}`,
      );
    forBulk(proc.pid!, writeMany, find);
    queries.Q10_live_freshness = await measureQueryTask("Q10_live_freshness", async () => {
      seq++;
      const d = readFreshDoc(seq);
      await q(
        `INSERT INTO docs (id,title,code,body,tenant_id,status,year) VALUES (${d.id},'${esc(d.title)}','${esc(d.code)}','${esc(d.body)}',${d.tenant_id},'${d.status}',${d.year})`,
      );
      const ids = await find(d.token);
      if (ids.length !== 1 || ids[0] !== d.id) {
        throw new Error(`manticore freshness mismatch for ${d.token}: ${JSON.stringify(ids)}`);
      }
      return { supported: true, ids: [d.id], totalHits: 1 };
    });

    const result: ArmResult = {
      arm: "manticore_rt",
      version: "Manticore Search 32.1.3 (9d4cd4df2)",
      round,
      date: localDate(),
      mode: "RT table (stem_en, min_infix_len=2, expand_keywords=1, rt_mem_limit=512M)",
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
      notes: ["External search daemon (Manticore RT mode; with Manticore Buddy 4.4.11)."],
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
    await conn?.end().catch(() => {});
    // With Buddy it sometimes never ends on SIGTERM. Everything is measured by now.
    await stopProc(proc, 10_000);
  }
}

if (import.meta.main) {
  const round = Number(process.argv[2] ?? 1);
  const httpPort = Number(process.argv[3] ?? 19318);
  const outFile = process.argv[4]!;
  await runManticoreArm(round, httpPort, outFile);
}

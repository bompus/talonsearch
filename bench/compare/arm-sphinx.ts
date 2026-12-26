// Arm: Sphinx 3.9.1 (plain index via tsvpipe + searchd MySQL41 proto + RT table for live freshness)
import mysql from "mysql2/promise";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import {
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
  waitForSocket,
  runDirectory,
  socketDirectory,
  startServer,
  stopProc,
  type ArmResult,
  type QueryTiming,
  DOCS,
} from "./common.ts";
import { dirSizeBytes, dropFromCache } from "../measure.ts";

const SPHINX_BIN = path.join(ENGINES, "sphinx", "bin");

export async function runSphinxArm(round: number, outFile: string): Promise<ArmResult> {
  const meta = loadCorpusMeta();
  const sphinxTsv = path.join(WORK_DIR, `c${DOCS}.sphinx.tsv`);
  const runDir = runDirectory(`sphinx-r${round}`);
  fs.mkdirSync(path.join(runDir, "idx"));
  const socketPath = path.join(socketDirectory(), "s");

  const confPath = path.join(runDir, "sphinx.conf");
  fs.writeFileSync(
    confPath,
    `source docs_src {
  type = tsvpipe
  tsvpipe_command = cat '${sphinxTsv}'
}

index docs {
  source = docs_src
  path = ${runDir}/idx/docs
  morphology = stem_en
  min_infix_len = 2
  expand_keywords = 1
  field = title
  field = code
  field_string = body
  attr_uint = tenant_id
  attr_string = status
  attr_uint = year
}

index docs_rt {
  type = rt
  path = ${runDir}/idx/docs_rt
  rt_mem_limit = 256M
  morphology = stem_en
  min_infix_len = 2
  rt_field = title
  rt_field = code
  rt_field = body
  rt_attr_uint = tenant_id
  rt_attr_string = status
  rt_attr_uint = year
}

index everything {
  type = distributed
  local = docs
  local = docs_rt
}

indexer {
  mem_limit = 2047M
}

searchd {
  listen = ${socketPath}:mysql41
  log = ${runDir}/searchd.log
  pid_file = ${runDir}/searchd.pid
  binlog_path = ${runDir}/idx
}
`,
  );

  let peakBuildRssMB = 0;
  const buildSec = await timeOnceSec("indexer", () => {
    const r = spawnSync(
      "/usr/bin/time",
      ["-f", "MAXRSS_KB=%M", path.join(SPHINX_BIN, "indexer"), "-c", confPath, "docs"],
      {
        encoding: "utf8",
      },
    );
    if (r.status !== 0) {
      throw new Error(`sphinx indexer failed: ${r.stderr}\n${r.stdout}`);
    }
    const m = r.stderr.match(/MAXRSS_KB=(\d+)/);
    if (m) {
      peakBuildRssMB = Number((Number(m[1]) / 1024).toFixed(1));
    }
  });
  const indexDiskMB = Number((dirSizeBytes(path.join(runDir, "idx")) / 1048576).toFixed(2));

  const upAt = performance.now();
  dropFromCache(runDir);
  const proc = startServer(path.join(SPHINX_BIN, "searchd"), ["-c", confPath, "--nodetach"], {
    stdio: "ignore",
  });
  let conn: mysql.Connection | null = null;
  try {
    await waitForSocket(socketPath, proc);
    conn = await mysql.createConnection({ socketPath });
    const restartSec = Number(((performance.now() - upAt) / 1000).toFixed(1));

    const q = async <T = Record<string, unknown>>(s: string): Promise<T[]> => {
      const [rows] = await conn!.query(s);
      return rows as T[];
    };

    const status = await q<{ Variable_name: string; Value: string }>("SHOW INDEX docs STATUS");
    requireAllDocuments(Number(status.find((s) => s.Variable_name === "indexed_documents")?.Value));

    const queries: Record<string, QueryTiming> = {};
    queries.Q1_keyword_common = await measureQueryTask("Q1_keyword_common", async () => {
      const rows = await q<{ id: number }>("SELECT id FROM docs WHERE MATCH('overtime') LIMIT 20");
      return { supported: true, ids: rows.map((r) => Number(r.id)) };
    });
    queries.Q2_stemming = await measureQueryTask(
      "Q2_stemming",
      async () => ({
        supported: true,
        ids: (await q<{ id: number }>("SELECT id FROM docs WHERE MATCH('nurses') LIMIT 20")).map(
          (r) => Number(r.id),
        ),
      }),
      {
        countFn: async () =>
          Number((await q<{ Value: string }>("SHOW META LIKE 'total_found'"))[0]?.Value ?? 0),
      },
    );
    queries.Q3_boolean_or = await measureQueryTask("Q3_boolean_or", async () => {
      const rows = await q<{ id: number }>(
        "SELECT id FROM docs WHERE MATCH('family | leave') LIMIT 20",
      );
      return { supported: true, ids: rows.map((r) => Number(r.id)) };
    });
    queries.Q4_phrase = await measureQueryTask("Q4_phrase", async () => {
      const rows = await q<{ id: number }>(
        `SELECT id FROM docs WHERE MATCH('"paid family leave"') LIMIT 20`,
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
        ids: (await q<{ id: number }>("SELECT id FROM docs WHERE MATCH('subpoena') LIMIT 20")).map(
          (r) => Number(r.id),
        ),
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
            "SELECT id FROM docs WHERE MATCH('handbook') AND tenant_id = 7 AND status = 'active' AND year >= 2023 LIMIT 20",
          )
        ).map((r) => Number(r.id)),
      }),
      {
        countFn: async () =>
          Number((await q<{ Value: string }>("SHOW META LIKE 'total_found'"))[0]?.Value ?? 0),
      },
    );
    queries.Q8_typo_fuzzy = await measureQueryTask("Q8_typo_fuzzy", () => ({
      supported: false,
      ids: [],
      note: "Sphinx 3.9 has no built-in fuzzy edit-distance query operator (requires CALL SUGGEST)",
    }));
    queries.Q9_snippet = await measureQueryTask("Q9_snippet", async () => {
      const rows = await q<{ id: number; snip: string }>(
        `SELECT id, SNIPPET(body, '"registered nurse"', 'before_match=<mark>', 'after_match=</mark>') AS snip FROM docs WHERE MATCH('"registered nurse"') LIMIT 20`,
      );
      return {
        supported: true,
        ids: rows.map((r) => Number(r.id)),
        sampleSnippet: rows[0]?.snip,
      };
    });

    // Before the writes, because a fast engine makes many more of them in the same time.
    const daemonMem = readTreeRssMB(proc.pid!);
    let seq = 0;
    const escSql = (s: string) => s.replace(/\\/g, "\\\\").replace(/'/g, "\\'");
    const find = async (token: string) =>
      (await q<{ id: number }>(`SELECT id FROM everything WHERE MATCH('${token}') LIMIT 5`)).map(
        (r) => Number(r.id),
      );
    const writeMany = (docs: BulkDoc[]) =>
      q(
        `INSERT INTO docs_rt (id, title, code, body, tenant_id, status, year) VALUES ${docs.map((d) => `(${d.id}, '${escSql(d.title)}', '${escSql(d.code)}', '${escSql(d.body)}', ${d.tenant_id}, '${d.status}', ${d.year})`).join(",")}`,
      );
    forBulk(proc.pid!, writeMany, find);
    queries.Q10_live_freshness = await measureQueryTask("Q10_live_freshness", async () => {
      seq++;
      const d = readFreshDoc(seq);
      await q(
        `INSERT INTO docs_rt (id, title, code, body, tenant_id, status, year) VALUES (${d.id}, '${escSql(d.title)}', '${escSql(d.code)}', '${escSql(d.body)}', ${d.tenant_id}, '${d.status}', ${d.year})`,
      );
      const ids = await find(d.token);
      if (ids.length !== 1 || ids[0] !== d.id) {
        throw new Error(`sphinx_rt freshness mismatch for ${d.token}: ${JSON.stringify(ids)}`);
      }
      return {
        supported: true,
        ids: [d.id],
        totalHits: 1,
        note: "Written to an RT index and searched together with the plain one",
      };
    });

    const result: ArmResult = {
      arm: "sphinx",
      version: "Sphinx 3.9.1 (141d2ea31)",
      round,
      date: localDate(),
      mode: "plain index (stem_en, min_infix_len=2, expand_keywords=1) + RT table for Q10",
      corpusSha256: meta.jsonlSha256,
      docCount: meta.docCount,
      build: {
        totalSec: buildSec,
        indexDiskMB,
        totalDiskMB: indexDiskMB,
        peakRssMB: Math.max(peakBuildRssMB, daemonMem.hwmMB),
        steadyRssMB: daemonMem.rssMB,
        ownMB: daemonMem.ownMB,
        restartSec,
      },
      queries,
      notes: [
        "External search daemon (separate from DB; plain index needs delta/merge or RT sync pipeline).",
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
    await conn?.end().catch(() => {});
    await stopProc(proc);
  }
}

if (import.meta.main) {
  const round = Number(process.argv[2] ?? 1);
  const outFile = process.argv[3]!;
  await runSphinxArm(round, outFile);
}

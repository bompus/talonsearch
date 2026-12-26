// Arm: SQLite 3.54.1 FTS5 (porter unicode61 + trigram aux table for infix + B-tree ACL index)
import { Database } from "bun:sqlite";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import {
  CORPUS_JSONL,
  WORK_DIR,
  loadCorpusMeta,
  localDate,
  type BulkDoc,
  forBulk,
  measureQueryTask,
  readFreshDoc,
  requireAllDocuments,
  readProcRssMB,
  timeOnceSec,
  type ArmResult,
  type QueryTiming,
  runDirectory,
} from "./common.ts";
import { dropFromCache } from "../measure.ts";
import { corpusLines } from "./lines.ts";

export async function runSqliteArm(round: number, outFile: string): Promise<ArmResult> {
  const meta = loadCorpusMeta();
  const name = `sqlite_fts5-r${round}`;
  const runDir =
    process.env.PHASE === "search" ? path.join(WORK_DIR, `run-${name}`) : runDirectory(name);
  const saved = path.join(runDir, "build.json");
  const dbPath = path.join(runDir, "search.sqlite");

  const db = new Database(dbPath);
  db.exec(`
    PRAGMA journal_mode = WAL;
    PRAGMA synchronous = NORMAL;
    PRAGMA cache_size = -1000000;
    PRAGMA temp_store = MEMORY;
  `);
  if (process.env.PHASE !== "search") {
    db.exec(`
    CREATE TABLE docs (
      id INTEGER PRIMARY KEY,
      tenant_id INTEGER NOT NULL,
      category TEXT NOT NULL,
      status TEXT NOT NULL,
      year INTEGER NOT NULL,
      code TEXT NOT NULL,
      title TEXT NOT NULL,
      body TEXT NOT NULL
    );
    CREATE INDEX docs_acl_idx ON docs(tenant_id, status, year, id);
    CREATE VIRTUAL TABLE docs_fts USING fts5(
      title, code, body,
      content='docs', content_rowid='id',
      tokenize='porter unicode61'
    );
    CREATE VIRTUAL TABLE docs_trigram USING fts5(
      title, code,
      content='docs', content_rowid='id',
      tokenize='trigram'
    );
  `);
  }
  const version = (db.query("SELECT sqlite_version() AS v").get() as { v: string }).v;

  let b: any;
  if (process.env.PHASE !== "search") {
    const loadSec = await timeOnceSec("load", () => {
      const ins = db.prepare(
        "INSERT INTO docs (id, tenant_id, category, status, year, code, title, body) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
      );
      const tx = db.transaction(() => {
        for (const line of corpusLines(CORPUS_JSONL)) {
          const d = JSON.parse(line);
          ins.run(d.id, d.tenant_id, d.category, d.status, d.year, d.code, d.title, d.body);
        }
      });
      tx();
    });

    const indexSec = await timeOnceSec("index", () => {
      db.exec(`
      INSERT INTO docs_fts(docs_fts) VALUES('rebuild');
      INSERT INTO docs_trigram(docs_trigram) VALUES('rebuild');
      INSERT INTO docs_fts(docs_fts) VALUES('optimize');
      INSERT INTO docs_trigram(docs_trigram) VALUES('optimize');
      ANALYZE;
    `);
    });

    const memBuild = readProcRssMB(process.pid);
    requireAllDocuments((db.query("SELECT COUNT(*) AS c FROM docs").get() as { c: number }).c);
    // Pages in the log are counted once they are in the database.
    db.query("PRAGMA wal_checkpoint(TRUNCATE)").all();
    const totalBytes = fs.statSync(dbPath).size;

    // Measure FTS index pages via dbstat if compiled in, else estimate via total minus raw table
    let indexDiskMB = Number((totalBytes / 1048576).toFixed(2));
    try {
      const idxBytes = db
        .query(
          "SELECT SUM(pgsize) AS b FROM dbstat WHERE name LIKE 'docs_fts%' OR name LIKE 'docs_trigram%' OR name = 'docs_acl_idx'",
        )
        .get() as { b: number | null };
      if (idxBytes.b) {
        indexDiskMB = Number((idxBytes.b / 1048576).toFixed(2));
      }
    } catch {
      // dbstat unavailable
    }

    fs.writeFileSync(
      saved,
      JSON.stringify({ loadSec, indexSec, indexDiskMB, totalBytes, memBuild }),
    );
    db.close();
    dropFromCache(runDir);
    const r = spawnSync(process.execPath, [import.meta.path, `${round}`, outFile], {
      env: { ...process.env, PHASE: "search" },
      stdio: "inherit",
    });
    if (r.status !== 0) {
      throw new Error("the search phase failed");
    }
    return JSON.parse(fs.readFileSync(outFile, "utf8"));
  }
  b = JSON.parse(fs.readFileSync(saved, "utf8"));
  const { loadSec, indexSec, indexDiskMB, totalBytes, memBuild } = b;

  const qCommon = db.prepare(
    "SELECT rowid AS id FROM docs_fts WHERE docs_fts MATCH 'overtime' ORDER BY bm25(docs_fts, 5.0, 2.0, 1.0) LIMIT 20",
  );
  const qStem = db.prepare(
    "SELECT rowid AS id FROM docs_fts WHERE docs_fts MATCH 'nurses' ORDER BY bm25(docs_fts, 5.0, 2.0, 1.0) LIMIT 20",
  );
  const qStemCount = db.prepare("SELECT COUNT(*) AS c FROM docs_fts WHERE docs_fts MATCH 'nurses'");
  const qOr = db.prepare(
    "SELECT rowid AS id FROM docs_fts WHERE docs_fts MATCH 'family OR leave' ORDER BY bm25(docs_fts, 5.0, 2.0, 1.0) LIMIT 20",
  );
  const qPhrase = db.prepare(
    `SELECT rowid AS id FROM docs_fts WHERE docs_fts MATCH '"paid family leave"' ORDER BY bm25(docs_fts, 5.0, 2.0, 1.0) LIMIT 20`,
  );
  const qInfix = db.prepare(
    `SELECT rowid AS id FROM docs_trigram WHERE docs_trigram MATCH '"ueen"' LIMIT 20`,
  );
  const qInfixCount = db.prepare(
    `SELECT COUNT(*) AS c FROM docs_trigram WHERE docs_trigram MATCH '"ueen"'`,
  );
  const qRare = db.prepare(
    "SELECT rowid AS id FROM docs_fts WHERE docs_fts MATCH 'subpoena' ORDER BY bm25(docs_fts, 5.0, 2.0, 1.0) LIMIT 20",
  );
  const qRareCount = db.prepare(
    "SELECT COUNT(*) AS c FROM docs_fts WHERE docs_fts MATCH 'subpoena'",
  );
  const qAcl = db.prepare(`
    SELECT d.id
    FROM docs_fts f
    JOIN docs d ON d.id = f.rowid
    WHERE docs_fts MATCH 'handbook'
      AND d.tenant_id = 7 AND d.status = 'active' AND d.year >= 2023
    ORDER BY bm25(docs_fts, 5.0, 2.0, 1.0)
    LIMIT 20
  `);
  const qAclCount = db.prepare(`
    SELECT COUNT(*) AS c
    FROM docs_fts f
    JOIN docs d ON d.id = f.rowid
    WHERE docs_fts MATCH 'handbook'
      AND d.tenant_id = 7 AND d.status = 'active' AND d.year >= 2023
  `);
  const qSnippet = db.prepare(`
    SELECT rowid AS id, snippet(docs_fts, 2, '<mark>', '</mark>', '...', 24) AS snip
    FROM docs_fts
    WHERE docs_fts MATCH '"registered nurse"'
    ORDER BY bm25(docs_fts, 5.0, 2.0, 1.0)
    LIMIT 20
  `);

  const queries: Record<string, QueryTiming> = {};
  queries.Q1_keyword_common = await measureQueryTask("Q1_keyword_common", () => {
    const rows = qCommon.all() as { id: number }[];
    return { supported: true, ids: rows.map((r) => r.id) };
  });
  queries.Q2_stemming = await measureQueryTask(
    "Q2_stemming",
    () => ({ supported: true, ids: (qStem.all() as { id: number }[]).map((r) => r.id) }),
    { countFn: () => (qStemCount.get() as { c: number }).c },
  );
  queries.Q3_boolean_or = await measureQueryTask("Q3_boolean_or", () => {
    const rows = qOr.all() as { id: number }[];
    return { supported: true, ids: rows.map((r) => r.id) };
  });
  queries.Q4_phrase = await measureQueryTask("Q4_phrase", () => {
    const rows = qPhrase.all() as { id: number }[];
    return { supported: true, ids: rows.map((r) => r.id) };
  });
  queries.Q5_infix_admin = await measureQueryTask(
    "Q5_infix_admin",
    () => ({ supported: true, ids: (qInfix.all() as { id: number }[]).map((r) => r.id) }),
    { countFn: () => (qInfixCount.get() as { c: number }).c },
  );
  queries.Q6_rare_term = await measureQueryTask(
    "Q6_rare_term",
    () => ({ supported: true, ids: (qRare.all() as { id: number }[]).map((r) => r.id) }),
    { countFn: () => (qRareCount.get() as { c: number }).c },
  );
  queries.Q7_filtered_acl = await measureQueryTask(
    "Q7_filtered_acl",
    () => ({ supported: true, ids: (qAcl.all() as { id: number }[]).map((r) => r.id) }),
    { countFn: () => (qAclCount.get() as { c: number }).c },
  );
  queries.Q8_typo_fuzzy = await measureQueryTask("Q8_typo_fuzzy", () => ({
    supported: false,
    ids: [],
    note: "FTS5 has no native fuzzy/edit-distance typo tolerance",
  }));
  queries.Q9_snippet = await measureQueryTask("Q9_snippet", () => {
    const rows = qSnippet.all() as { id: number; snip: string }[];
    return { supported: true, ids: rows.map((r) => r.id), sampleSnippet: rows[0]?.snip };
  });

  // Q10: Live write -> immediately searchable (transactional SQLite + FTS5 + trigram sync)
  const insDoc = db.prepare(
    "INSERT INTO docs (id, tenant_id, category, status, year, code, title, body) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
  );
  const insFts = db.prepare("INSERT INTO docs_fts (rowid, title, code, body) VALUES (?, ?, ?, ?)");
  const insTri = db.prepare("INSERT INTO docs_trigram (rowid, title, code) VALUES (?, ?, ?)");
  const qFresh = db.prepare("SELECT rowid AS id FROM docs_fts WHERE docs_fts MATCH ? LIMIT 5");
  // Before the writes, because a fast engine makes many more of them in the same time.
  const memEnd = readProcRssMB(process.pid);
  let seq = 0;
  const writeOneTx = db.transaction((d: ReturnType<typeof readFreshDoc>) => {
    insDoc.run(d.id, d.tenant_id, d.category, d.status, d.year, d.code, d.title, d.body);
    insFts.run(d.id, d.title, d.code, d.body);
    insTri.run(d.id, d.title, d.code);
  });
  const find = (token: string) => (qFresh.all(token) as { id: number }[]).map((r) => r.id);
  forBulk(
    process.pid,
    db.transaction((docs: BulkDoc[]) => {
      for (const d of docs) {
        insDoc.run(d.id, d.tenant_id, d.category, d.status, d.year, d.code, d.title, d.body);
        insFts.run(d.id, d.title, d.code, d.body);
        insTri.run(d.id, d.title, d.code);
      }
    }),
    find,
  );
  queries.Q10_live_freshness = await measureQueryTask("Q10_live_freshness", () => {
    seq++;
    const d = readFreshDoc(seq);
    writeOneTx(d);
    const ids = find(d.token);
    if (ids.length !== 1 || ids[0] !== d.id) {
      throw new Error(`sqlite_fts5 freshness mismatch for ${d.token}: ${JSON.stringify(ids)}`);
    }
    return { supported: true, ids: [d.id], totalHits: 1 };
  });

  db.close();

  const result: ArmResult = {
    arm: "sqlite_fts5",
    version: `SQLite ${version} (bun:sqlite, Bun ${Bun.version})`,
    round,
    date: localDate(),
    mode: "embedded WAL + synchronous=NORMAL + FTS5 porter + FTS5 trigram",
    corpusSha256: meta.jsonlSha256,
    docCount: meta.docCount,
    build: {
      loadSec,
      indexSec,
      totalSec: Number((loadSec + indexSec).toFixed(3)),
      indexDiskMB,
      totalDiskMB: Number((totalBytes / 1048576).toFixed(2)),
      peakRssMB: Number(Math.max(memBuild.hwmMB, memEnd.hwmMB).toFixed(1)),
      steadyRssMB: Number(memEnd.rssMB.toFixed(1)),
      ownMB: Number(memEnd.ownMB.toFixed(1)),
    },
    queries,
    notes: [
      "In-process embedded SQLite (no TCP/IPC hop). Includes both FTS5 porter and FTS5 trigram aux table.",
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
}

if (import.meta.main) {
  const round = Number(process.argv[2] ?? 1);
  const outFile = process.argv[3]!;
  await runSqliteArm(round, outFile);
}

// PostgreSQL 19.0: pg_native, pg_textsearch, pg_search, pgroonga
import { SQL } from "bun";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import {
  CORPUS_TSV,
  PGBIN,
  PGLIB,
  PGSHARE,
  PG_ENV,
  loadCorpusMeta,
  localDate,
  forBulk,
  type BulkDoc,
  measureQueryTask,
  readFreshDoc,
  requireAllDocuments,
  readTreeRssMB,
  timeOnceSec,
  type ArmResult,
  type QueryTiming,
  runDirectory,
  socketDirectory,
  whenDone,
} from "./common.ts";
import { dropFromCache } from "../measure.ts";

type PgArmKind = "pg_native" | "pg_textsearch" | "pg_search" | "pgroonga";

function runPgCmd(bin: string, args: string[]) {
  const r = spawnSync(path.join(PGBIN, bin), args, { env: PG_ENV, encoding: "utf8" });
  if (r.status !== 0) {
    throw new Error(
      `${bin} ${args.join(" ")} failed (exit ${r.status}):\n${r.stderr}\n${r.stdout}`,
    );
  }
  return r.stdout;
}

export async function runPgArm(
  arm: PgArmKind,
  round: number,
  port: number,
  outFile: string,
): Promise<ArmResult> {
  const meta = loadCorpusMeta();
  const runDir = runDirectory(`${arm}-r${round}`);
  const dataDir = path.join(runDir, "data");
  const sockets = socketDirectory();
  whenDone(() => {
    if (fs.existsSync(path.join(dataDir, "postmaster.pid"))) {
      runPgCmd("pg_ctl", ["-D", dataDir, "-m", "immediate", "-w", "stop"]);
    }
  });
  const logFile = path.join(runDir, "pg.log");

  const preload =
    arm === "pg_textsearch" ? "pg_textsearch" : arm === "pg_search" ? "pg_search" : "";

  runPgCmd("initdb", [
    "-D",
    dataDir,
    "-L",
    PGSHARE,
    "-U",
    "postgres",
    "--auth=trust",
    "--encoding=UTF8",
    "--no-sync",
  ]);
  fs.appendFileSync(
    path.join(dataDir, "postgresql.conf"),
    `listen_addresses = ''
port = ${port}
unix_socket_directories = '${sockets}'
default_text_search_config = 'pg_catalog.english'
dynamic_library_path = '${PGLIB}:$libdir'
extension_control_path = '${PGSHARE}/extension:$system'
${preload ? `shared_preload_libraries = '${preload}'` : ""}
shared_buffers = 8GB
work_mem = 256MB
maintenance_work_mem = 2GB
max_worker_processes = 24
max_parallel_workers = 16
max_parallel_maintenance_workers = 8
max_parallel_workers_per_gather = 2
effective_cache_size = 24GB
max_wal_size = 32GB
synchronous_commit = off
jit = off
`,
  );

  try {
    runPgCmd("pg_ctl", ["-D", dataDir, "-l", logFile, "-w", "start"]);
  } catch (e) {
    const pgLog = fs.existsSync(logFile) ? fs.readFileSync(logFile, "utf8") : "(no pg.log)";
    throw new Error(`${String(e)}\n--- pg.log ---\n${pgLog}`, { cause: e });
  }
  let postmasterPid = Number(
    fs.readFileSync(path.join(dataDir, "postmaster.pid"), "utf8").split("\n")[0],
  );

  const connect = () =>
    new SQL({
      adapter: "postgres",
      path: sockets,
      port,
      username: "postgres",
      database: "postgres",
      max: 4,
      idleTimeout: 0,
      connectionTimeout: 0,
    });
  let sql = connect();
  try {
    const verRow = await sql`SELECT version() AS v`;
    let extVer = "";

    // Create base table + extensions
    if (arm === "pg_native") {
      await sql.unsafe("CREATE EXTENSION pg_trgm;");
      extVer = (await sql`SELECT extversion FROM pg_extension WHERE extname = 'pg_trgm'`)[0]
        .extversion;
      await sql.unsafe(`
        CREATE TABLE docs (
          id integer PRIMARY KEY,
          tenant_id integer NOT NULL,
          category text NOT NULL,
          status text NOT NULL,
          year integer NOT NULL,
          code text NOT NULL,
          title text NOT NULL,
          body text NOT NULL,
          tsv tsvector GENERATED ALWAYS AS (
            setweight(to_tsvector('english', coalesce(title, '')), 'A') ||
            setweight(to_tsvector('english', coalesce(code, '')), 'B') ||
            setweight(to_tsvector('english', coalesce(body, '')), 'C')
          ) STORED
        );
      `);
    } else if (arm === "pg_textsearch") {
      await sql.unsafe("CREATE EXTENSION pg_textsearch; CREATE EXTENSION pg_trgm;");
      extVer = (await sql`SELECT extversion FROM pg_extension WHERE extname = 'pg_textsearch'`)[0]
        .extversion;
      await sql.unsafe(`
        CREATE TABLE docs (
          id integer PRIMARY KEY,
          tenant_id integer NOT NULL,
          category text NOT NULL,
          status text NOT NULL,
          year integer NOT NULL,
          code text NOT NULL,
          title text NOT NULL,
          body text NOT NULL,
          search_text text GENERATED ALWAYS AS (title || ' ' || code || ' ' || body) STORED
        );
      `);
    } else if (arm === "pg_search") {
      await sql.unsafe("CREATE EXTENSION pg_search;");
      extVer = (await sql`SELECT extversion FROM pg_extension WHERE extname = 'pg_search'`)[0]
        .extversion;
      await sql.unsafe(`
        CREATE TABLE docs (
          id integer PRIMARY KEY,
          tenant_id integer NOT NULL,
          category text NOT NULL,
          status text NOT NULL,
          year integer NOT NULL,
          code text NOT NULL,
          title text NOT NULL,
          body text NOT NULL
        );
      `);
    } else {
      await sql.unsafe("CREATE EXTENSION pgroonga;");
      extVer = (await sql`SELECT extversion FROM pg_extension WHERE extname = 'pgroonga'`)[0]
        .extversion;
      await sql.unsafe(`
        CREATE TABLE docs (
          id integer PRIMARY KEY,
          tenant_id integer NOT NULL,
          category text NOT NULL,
          status text NOT NULL,
          year integer NOT NULL,
          code text NOT NULL,
          title text NOT NULL,
          body text NOT NULL
        );
      `);
    }

    // 1. Timed COPY load
    const loadSec = await timeOnceSec("copy", () => {
      runPgCmd("psql", [
        "-h",
        sockets,
        "-p",
        String(port),
        "-U",
        "postgres",
        "-d",
        "postgres",
        "-v",
        "ON_ERROR_STOP=1",
        "-c",
        `\\copy docs(id, tenant_id, category, status, year, code, title, body) FROM '${CORPUS_TSV}' WITH (FORMAT text)`,
      ]);
    });

    // 2. Timed index build + ANALYZE
    const indexSec = await timeOnceSec("index", async () => {
      await sql.unsafe("CREATE INDEX docs_acl_idx ON docs (tenant_id, status, year, id);");
      if (arm === "pg_native") {
        await sql.unsafe("CREATE INDEX docs_tsv_gin ON docs USING gin (tsv);");
        await sql.unsafe(
          "CREATE INDEX docs_trgm_gin ON docs USING gin ((title || ' ' || code) gin_trgm_ops);",
        );
      } else if (arm === "pg_textsearch") {
        await sql.unsafe(
          "CREATE INDEX docs_bm25_idx ON docs USING bm25 (search_text) WITH (text_config = 'english');",
        );
        await sql.unsafe(
          "CREATE INDEX docs_trgm_gin ON docs USING gin ((title || ' ' || code) gin_trgm_ops);",
        );
      } else if (arm === "pg_search") {
        await sql.unsafe(`
          CREATE INDEX docs_parade_idx ON docs USING paradedb (
            id,
            tenant_id,
            status,
            year,
            code,
            (title::pdb.simple('stemmer=english')),
            (body::pdb.simple('stemmer=english'))
          ) WITH (key_field = 'id');
        `);
      } else {
        await sql.unsafe(`
          CREATE INDEX docs_pgroonga_fts ON docs USING pgroonga (
            id, tenant_id, status, year, code, title, body
          ) WITH (
            plugins = 'token_filters/stem',
            tokenizer = 'TokenBigram',
            normalizer = 'NormalizerNFKC150',
            token_filters = 'TokenFilterStem'
          );
          CREATE INDEX docs_pgroonga_infix ON docs USING pgroonga (
            (title || ' ' || code)
          ) WITH (
            tokenizer = 'TokenBigramSplitSymbolAlphaDigit',
            normalizer = 'NormalizerNFKC150'
          );
        `);
      }
      await sql.unsafe("ANALYZE docs;");
    });

    const memAfterBuild = readTreeRssMB(postmasterPid);
    const sizeRow = (
      await sql`
      SELECT
        pg_indexes_size('docs') AS idx_bytes,
        pg_total_relation_size('docs') AS total_bytes
    `
    )[0];

    let indexDiskMB = Number((Number(sizeRow.idx_bytes) / 1048576).toFixed(2));
    let totalDiskMB = Number((Number(sizeRow.total_bytes) / 1048576).toFixed(2));

    // For PGroonga, its Groonga files live under base/<dboid>/pgrn* outside pg_indexes_size
    if (arm === "pgroonga") {
      const pgrnFiles = fs
        .readdirSync(path.join(dataDir, "base", "5"))
        .filter((f) => f.startsWith("pgrn"));
      let pgrnBytes = 0;
      for (const f of pgrnFiles) {
        pgrnBytes += fs.statSync(path.join(dataDir, "base", "5", f)).size;
      }
      indexDiskMB = Number(((Number(sizeRow.idx_bytes) + pgrnBytes) / 1048576).toFixed(2));
      totalDiskMB = Number(((Number(sizeRow.total_bytes) + pgrnBytes) / 1048576).toFixed(2));
    }

    requireAllDocuments((await sql`SELECT count(*)::int AS c FROM docs`)[0].c);

    const downAt = performance.now();
    await sql.close();
    runPgCmd("pg_ctl", ["-D", dataDir, "-m", "fast", "-w", "-t", "3600", "stop"]);
    dropFromCache(dataDir);
    runPgCmd("pg_ctl", ["-D", dataDir, "-l", logFile, "-w", "-t", "3600", "start"]);
    postmasterPid = Number(
      fs.readFileSync(path.join(dataDir, "postmaster.pid"), "utf8").split("\n")[0],
    );
    sql = connect();
    const restartSec = Number(((performance.now() - downAt) / 1000).toFixed(1));

    const queries: Record<string, QueryTiming> = {};
    const notes: string[] = [];

    if (arm === "pg_native") {
      queries.Q1_keyword_common = await measureQueryTask("Q1_keyword_common", async () => {
        const rows = await sql`
          SELECT id FROM docs
          WHERE tsv @@ plainto_tsquery('english', 'overtime')
          ORDER BY ts_rank_cd(tsv, plainto_tsquery('english', 'overtime')) DESC
          LIMIT 20
        `;
        return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
      });
      queries.Q2_stemming = await measureQueryTask(
        "Q2_stemming",
        async () => {
          const rows = await sql`
            SELECT id FROM docs
            WHERE tsv @@ plainto_tsquery('english', 'nurses')
            ORDER BY ts_rank_cd(tsv, plainto_tsquery('english', 'nurses')) DESC
            LIMIT 20
          `;
          return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
        },
        {
          countFn: async () =>
            (
              await sql`SELECT count(*)::int AS c FROM docs WHERE tsv @@ plainto_tsquery('english', 'nurses')`
            )[0].c,
        },
      );
      queries.Q3_boolean_or = await measureQueryTask("Q3_boolean_or", async () => {
        const rows = await sql`
          SELECT id FROM docs
          WHERE tsv @@ to_tsquery('english', 'family | leave')
          ORDER BY ts_rank_cd(tsv, to_tsquery('english', 'family | leave')) DESC
          LIMIT 20
        `;
        return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
      });
      queries.Q4_phrase = await measureQueryTask("Q4_phrase", async () => {
        const rows = await sql`
          SELECT id FROM docs
          WHERE tsv @@ phraseto_tsquery('english', 'paid family leave')
          ORDER BY ts_rank_cd(tsv, phraseto_tsquery('english', 'paid family leave')) DESC
          LIMIT 20
        `;
        return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
      });
      queries.Q5_infix_admin = await measureQueryTask(
        "Q5_infix_admin",
        async () => {
          const rows = await sql`
            SELECT id FROM docs
            WHERE (title || ' ' || code) ILIKE '%ueen%'
            LIMIT 20
          `;
          return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
        },
        {
          countFn: async () =>
            (
              await sql`SELECT count(*)::int AS c FROM docs WHERE (title || ' ' || code) ILIKE '%ueen%'`
            )[0].c,
        },
      );
      queries.Q6_rare_term = await measureQueryTask(
        "Q6_rare_term",
        async () => {
          const rows = await sql`
            SELECT id FROM docs
            WHERE tsv @@ plainto_tsquery('english', 'subpoena')
            ORDER BY ts_rank_cd(tsv, plainto_tsquery('english', 'subpoena')) DESC
            LIMIT 20
          `;
          return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
        },
        {
          countFn: async () =>
            (
              await sql`SELECT count(*)::int AS c FROM docs WHERE tsv @@ plainto_tsquery('english', 'subpoena')`
            )[0].c,
        },
      );
      queries.Q7_filtered_acl = await measureQueryTask(
        "Q7_filtered_acl",
        async () => {
          const rows = await sql`
            SELECT id FROM docs
            WHERE tenant_id = 7 AND status = 'active' AND year >= 2023
              AND tsv @@ plainto_tsquery('english', 'handbook')
            ORDER BY ts_rank_cd(tsv, plainto_tsquery('english', 'handbook')) DESC
            LIMIT 20
          `;
          return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
        },
        {
          countFn: async () =>
            (
              await sql`
              SELECT count(*)::int AS c FROM docs
              WHERE tenant_id = 7 AND status = 'active' AND year >= 2023
                AND tsv @@ plainto_tsquery('english', 'handbook')
            `
            )[0].c,
        },
      );
      queries.Q8_typo_fuzzy = await measureQueryTask("Q8_typo_fuzzy", async () => {
        // pg_trgm word similarity against title+code (trigram index accelerated via <% operator)
        const rows = await sql`
          SELECT id FROM docs
          WHERE 'reimbursment' <% (title || ' ' || code)
          ORDER BY 'reimbursment' <<-> (title || ' ' || code) ASC
          LIMIT 20
        `;
        return {
          supported: rows.length > 0,
          ids: rows.map((r: { id: number }) => r.id),
          note: "via pg_trgm <% word-similarity on title+code",
        };
      });
      queries.Q9_snippet = await measureQueryTask("Q9_snippet", async () => {
        const rows = await sql`
          SELECT id, ts_headline('english', body, phraseto_tsquery('english', 'registered nurse'), 'StartSel=<mark>, StopSel=</mark>') AS snip
          FROM docs
          WHERE tsv @@ phraseto_tsquery('english', 'registered nurse')
          ORDER BY ts_rank_cd(tsv, phraseto_tsquery('english', 'registered nurse')) DESC
          LIMIT 20
        `;
        return {
          supported: true,
          ids: rows.map((r: { id: number }) => r.id),
          sampleSnippet: rows[0]?.snip,
        };
      });
    } else if (arm === "pg_textsearch") {
      queries.Q1_keyword_common = await measureQueryTask("Q1_keyword_common", async () => {
        const rows = await sql`
          SELECT id FROM docs
          ORDER BY search_text <@> to_bm25query('overtime', 'docs_bm25_idx')
          LIMIT 20
        `;
        return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
      });
      queries.Q2_stemming = await measureQueryTask("Q2_stemming", async () => {
        const rows = await sql`
          SELECT id FROM docs
          ORDER BY search_text <@> to_bm25query('nurses', 'docs_bm25_idx')
          LIMIT 20
        `;
        return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
      });
      queries.Q3_boolean_or = await measureQueryTask("Q3_boolean_or", async () => {
        const rows = await sql`
          SELECT id FROM docs
          ORDER BY search_text <@> to_bm25query('family leave', 'docs_bm25_idx')
          LIMIT 20
        `;
        return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
      });
      const phrase = (p: string) => `search_text @@ phraseto_tsquery('english', '${p}')`,
        byScore = (p: string) =>
          `ORDER BY search_text <@> to_bm25query('${p}', 'docs_bm25_idx') LIMIT 20`;
      queries.Q4_phrase = await measureQueryTask(
        "Q4_phrase",
        async () => ({
          supported: true,
          ids: (
            await sql.unsafe(
              `SELECT id FROM docs WHERE ${phrase("paid family leave")} ${byScore("paid family leave")}`,
            )
          ).map((r: { id: number }) => r.id),
        }),
        {
          countFn: async () =>
            (
              await sql.unsafe(
                `SELECT count(*)::int AS c FROM docs WHERE ${phrase("paid family leave")}`,
              )
            )[0].c,
        },
      );
      queries.Q5_infix_admin = await measureQueryTask(
        "Q5_infix_admin",
        async () => {
          const rows = await sql`
            SELECT id FROM docs WHERE (title || ' ' || code) ILIKE '%ueen%' LIMIT 20
          `;
          return {
            supported: true,
            ids: rows.map((r: { id: number }) => r.id),
            note: "via paired contrib/pg_trgm GIN (BM25 index itself is token-only)",
          };
        },
        {
          countFn: async () =>
            (
              await sql`SELECT count(*)::int AS c FROM docs WHERE (title || ' ' || code) ILIKE '%ueen%'`
            )[0].c,
        },
      );
      queries.Q6_rare_term = await measureQueryTask("Q6_rare_term", async () => {
        const rows = await sql`
          SELECT id FROM docs
          ORDER BY search_text <@> to_bm25query('subpoena', 'docs_bm25_idx')
          LIMIT 20
        `;
        return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
      });
      queries.Q7_filtered_acl = await measureQueryTask("Q7_filtered_acl", async () => {
        const rows = await sql`
          SELECT id FROM docs
          WHERE tenant_id = 7 AND status = 'active' AND year >= 2023
          ORDER BY search_text <@> to_bm25query('handbook', 'docs_bm25_idx')
          LIMIT 20
        `;
        return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
      });
      queries.Q8_typo_fuzzy = await measureQueryTask("Q8_typo_fuzzy", async () => {
        const rows = await sql`
          SELECT id FROM docs
          WHERE 'reimbursment' <% (title || ' ' || code)
          ORDER BY 'reimbursment' <<-> (title || ' ' || code) ASC
          LIMIT 20
        `;
        return {
          supported: rows.length > 0,
          ids: rows.map((r: { id: number }) => r.id),
          note: "via paired contrib/pg_trgm <% (pg_textsearch itself has no fuzzy)",
        };
      });
      queries.Q9_snippet = await measureQueryTask("Q9_snippet", async () => {
        const rows = await sql.unsafe(
          `SELECT id, ts_headline('english', body, phraseto_tsquery('english', 'registered nurse'), 'StartSel=<mark>, StopSel=</mark>') AS snip FROM docs WHERE ${phrase("registered nurse")} ${byScore("registered nurse")}`,
        );
        return {
          supported: true,
          ids: rows.map((r: { id: number }) => r.id),
          sampleSnippet: rows[0]?.snip,
        };
      });
    } else if (arm === "pg_search") {
      queries.Q1_keyword_common = await measureQueryTask("Q1_keyword_common", async () => {
        const rows = await sql`
          SELECT id FROM docs
          WHERE title ||| 'overtime' OR body ||| 'overtime'
          ORDER BY pdb.score(id) DESC
          LIMIT 20
        `;
        return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
      });
      queries.Q2_stemming = await measureQueryTask(
        "Q2_stemming",
        async () => {
          const rows = await sql`
            SELECT id FROM docs
            WHERE title ||| 'nurses' OR body ||| 'nurses'
            ORDER BY pdb.score(id) DESC
            LIMIT 20
          `;
          return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
        },
        {
          countFn: async () =>
            (
              await sql`SELECT count(*)::int AS c FROM docs WHERE title ||| 'nurses' OR body ||| 'nurses'`
            )[0].c,
        },
      );
      queries.Q3_boolean_or = await measureQueryTask("Q3_boolean_or", async () => {
        const rows = await sql`
          SELECT id FROM docs
          WHERE title ||| 'family leave' OR body ||| 'family leave'
          ORDER BY pdb.score(id) DESC
          LIMIT 20
        `;
        return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
      });
      queries.Q4_phrase = await measureQueryTask("Q4_phrase", async () => {
        const rows = await sql`
          SELECT id FROM docs
          WHERE title ### 'paid family leave' OR body ### 'paid family leave'
          ORDER BY pdb.score(id) DESC
          LIMIT 20
        `;
        return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
      });
      queries.Q5_infix_admin = await measureQueryTask(
        "Q5_infix_admin",
        async () => {
          const rows = await sql`
            SELECT id FROM docs
            WHERE title @@@ pdb.regex('.*ueen.*') OR code @@@ pdb.regex('.*ueen.*')
            LIMIT 20
          `;
          return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
        },
        {
          countFn: async () =>
            (
              await sql`SELECT count(*)::int AS c FROM docs WHERE title @@@ pdb.regex('.*ueen.*') OR code @@@ pdb.regex('.*ueen.*')`
            )[0].c,
        },
      );
      queries.Q6_rare_term = await measureQueryTask(
        "Q6_rare_term",
        async () => {
          const rows = await sql`
            SELECT id FROM docs
            WHERE body ||| 'subpoena'
            ORDER BY pdb.score(id) DESC
            LIMIT 20
          `;
          return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
        },
        {
          countFn: async () =>
            (await sql`SELECT count(*)::int AS c FROM docs WHERE body ||| 'subpoena'`)[0].c,
        },
      );
      queries.Q7_filtered_acl = await measureQueryTask(
        "Q7_filtered_acl",
        async () => {
          const rows = await sql`
            SELECT id FROM docs
            WHERE (title ||| 'handbook' OR body ||| 'handbook')
              AND tenant_id = 7 AND status === 'active' AND year >= 2023
            ORDER BY pdb.score(id) DESC
            LIMIT 20
          `;
          return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
        },
        {
          countFn: async () =>
            (
              await sql`
              SELECT count(*)::int AS c FROM docs
              WHERE (title ||| 'handbook' OR body ||| 'handbook')
                AND tenant_id = 7 AND status === 'active' AND year >= 2023
            `
            )[0].c,
        },
      );
      queries.Q8_typo_fuzzy = await measureQueryTask("Q8_typo_fuzzy", async () => {
        const rows = await sql`
          SELECT id FROM docs
          WHERE title ||| 'reimbursment'::pdb.fuzzy(1) OR body ||| 'reimbursment'::pdb.fuzzy(1)
          ORDER BY pdb.score(id) DESC
          LIMIT 20
        `;
        return { supported: rows.length > 0, ids: rows.map((r: { id: number }) => r.id) };
      });
      queries.Q9_snippet = await measureQueryTask("Q9_snippet", async () => {
        const rows = await sql`
          SELECT id, pdb.snippet(body, '<mark>', '</mark>') AS snip
          FROM docs
          WHERE body ### 'registered nurse'
          ORDER BY pdb.score(id) DESC
          LIMIT 20
        `;
        return {
          supported: true,
          ids: rows.map((r: { id: number }) => r.id),
          sampleSnippet: rows[0]?.snip,
        };
      });
    } else {
      queries.Q1_keyword_common = await measureQueryTask("Q1_keyword_common", async () => {
        const rows = await sql`
          SELECT id FROM docs
          WHERE title &@~ 'overtime' OR body &@~ 'overtime'
          ORDER BY pgroonga_score(tableoid, ctid) DESC
          LIMIT 20
        `;
        return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
      });
      queries.Q2_stemming = await measureQueryTask(
        "Q2_stemming",
        async () => {
          const rows = await sql`
            SELECT id FROM docs
            WHERE title &@~ 'nurses' OR body &@~ 'nurses'
            ORDER BY pgroonga_score(tableoid, ctid) DESC
            LIMIT 20
          `;
          return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
        },
        {
          countFn: async () =>
            (
              await sql`SELECT count(*)::int AS c FROM docs WHERE title &@~ 'nurses' OR body &@~ 'nurses'`
            )[0].c,
        },
      );
      queries.Q3_boolean_or = await measureQueryTask("Q3_boolean_or", async () => {
        const rows = await sql`
          SELECT id FROM docs
          WHERE title &@~ 'family OR leave' OR body &@~ 'family OR leave'
          ORDER BY pgroonga_score(tableoid, ctid) DESC
          LIMIT 20
        `;
        return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
      });
      queries.Q4_phrase = await measureQueryTask("Q4_phrase", async () => {
        const rows = await sql`
          SELECT id FROM docs
          WHERE title &@~ '"paid family leave"' OR body &@~ '"paid family leave"'
          ORDER BY pgroonga_score(tableoid, ctid) DESC
          LIMIT 20
        `;
        return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
      });
      queries.Q5_infix_admin = await measureQueryTask(
        "Q5_infix_admin",
        async () => {
          const rows = await sql`
            SELECT id FROM docs
            WHERE (title || ' ' || code) &@ 'ueen'
            LIMIT 20
          `;
          return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
        },
        {
          countFn: async () =>
            (
              await sql`SELECT count(*)::int AS c FROM docs WHERE (title || ' ' || code) &@ 'ueen'`
            )[0].c,
        },
      );
      queries.Q6_rare_term = await measureQueryTask(
        "Q6_rare_term",
        async () => {
          const rows = await sql`
            SELECT id FROM docs
            WHERE body &@~ 'subpoena'
            ORDER BY pgroonga_score(tableoid, ctid) DESC
            LIMIT 20
          `;
          return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
        },
        {
          countFn: async () =>
            (await sql`SELECT count(*)::int AS c FROM docs WHERE body &@~ 'subpoena'`)[0].c,
        },
      );
      queries.Q7_filtered_acl = await measureQueryTask(
        "Q7_filtered_acl",
        async () => {
          const rows = await sql`
            SELECT id FROM docs
            WHERE tenant_id = 7 AND status = 'active' AND year >= 2023
              AND (title &@~ 'handbook' OR body &@~ 'handbook')
            ORDER BY pgroonga_score(tableoid, ctid) DESC
            LIMIT 20
          `;
          return { supported: true, ids: rows.map((r: { id: number }) => r.id) };
        },
        {
          countFn: async () =>
            (
              await sql`
              SELECT count(*)::int AS c FROM docs
              WHERE tenant_id = 7 AND status = 'active' AND year >= 2023
                AND (title &@~ 'handbook' OR body &@~ 'handbook')
            `
            )[0].c,
        },
      );
      const near = "pgroonga_condition('reimbursment', fuzzy_max_distance_ratio => 0.34)",
        typo = `title &@~ ${near} OR body &@~ ${near}`;
      queries.Q8_typo_fuzzy = await measureQueryTask(
        "Q8_typo_fuzzy",
        async () => ({
          supported: true,
          ids: (
            await sql.unsafe(
              `SELECT id FROM docs WHERE ${typo} ORDER BY pgroonga_score(tableoid, ctid) DESC LIMIT 20`,
            )
          ).map((r: { id: number }) => r.id),
        }),
        {
          countFn: async () =>
            (await sql.unsafe(`SELECT count(*)::int AS c FROM docs WHERE ${typo}`))[0].c,
        },
      );
      queries.Q9_snippet = await measureQueryTask("Q9_snippet", async () => {
        const rows = await sql`
          SELECT id, (pgroonga_snippet_html(body, ARRAY['registered nurse'], 200))[1] AS snip
          FROM docs
          WHERE body &@~ '"registered nurse"'
          ORDER BY pgroonga_score(tableoid, ctid) DESC
          LIMIT 20
        `;
        return {
          supported: true,
          ids: rows.map((r: { id: number }) => r.id),
          sampleSnippet: rows[0]?.snip,
        };
      });
    }

    // Q10: Live transactional write -> immediately searchable!
    // Before the writes, because a fast engine makes many more of them in the same time.
    const memEnd = readTreeRssMB(postmasterPid);
    let seq = 0;
    const find = async (token: string): Promise<number[]> => {
      let rows: { id: number }[];
      if (arm === "pg_native") {
        rows =
          await sql`SELECT id FROM docs WHERE tsv @@ plainto_tsquery('english', ${token}) LIMIT 5`;
      } else if (arm === "pg_textsearch") {
        const scored = (await sql`
            SELECT id, (search_text <@> to_bm25query(${token}, 'docs_bm25_idx')) AS score
            FROM docs
            ORDER BY search_text <@> to_bm25query(${token}, 'docs_bm25_idx')
            LIMIT 5
          `) as Array<{ id: number; score: number }>;
        rows = scored.filter((r) => Number(r.score) < 0);
      } else if (arm === "pg_search") {
        rows = await sql`SELECT id FROM docs WHERE body ||| ${token} LIMIT 5`;
      } else {
        rows = await sql`SELECT id FROM docs WHERE body &@ ${token} LIMIT 5`;
      }
      return rows.map((r) => r.id);
    };
    const writeMany = (docs: BulkDoc[]) => {
      const lit = (s: string) => `'${s.replace(/'/g, "''")}'`;
      return sql.unsafe(
        `INSERT INTO docs (id, tenant_id, category, status, year, code, title, body) VALUES ${docs.map((d) => `(${d.id},${d.tenant_id},${lit(d.category)},${lit(d.status)},${d.year},${lit(d.code)},${lit(d.title)},${lit(d.body)})`).join(",")}`,
      );
    };
    forBulk(postmasterPid, writeMany, find);
    queries.Q10_live_freshness = await measureQueryTask("Q10_live_freshness", async () => {
      seq++;
      const d = readFreshDoc(seq);
      await sql`
          INSERT INTO docs (id, tenant_id, category, status, year, code, title, body)
          VALUES (${d.id}, ${d.tenant_id}, ${d.category}, ${d.status}, ${d.year}, ${d.code}, ${d.title}, ${d.body})
        `;
      const ids = await find(d.token);
      if (ids.length !== 1 || ids[0] !== d.id) {
        throw new Error(`${arm} freshness mismatch for ${d.token}: ${JSON.stringify(ids)}`);
      }
      return { supported: true, ids: [d.id], totalHits: 1 };
    });

    const result: ArmResult = {
      arm,
      version: `PostgreSQL 19.0 + ${arm === "pg_native" ? `pg_trgm ${extVer}` : `${arm} ${extVer}`}`,
      round,
      date: localDate(),
      mode: `shared_buffers=8GB, work_mem=256MB, maintenance_work_mem=2GB, synchronous_commit=off, jit=off (${verRow[0].v.split(" ").slice(0, 2).join(" ")})`,
      corpusSha256: meta.jsonlSha256,
      docCount: meta.docCount,
      build: {
        loadSec,
        indexSec,
        totalSec: Number((loadSec + indexSec).toFixed(3)),
        indexDiskMB,
        totalDiskMB,
        peakRssMB: Math.max(memAfterBuild.hwmMB, memEnd.hwmMB),
        steadyRssMB: memEnd.rssMB,
        ownMB: memEnd.ownMB,
        restartSec,
      },
      queries,
      notes,
    };
    fs.writeFileSync(outFile, JSON.stringify(result, null, 2) + "\n");
    console.log(
      JSON.stringify({
        arm,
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
    await sql.close().catch(() => {});
  }
}

if (import.meta.main) {
  const arm = process.argv[2] as PgArmKind;
  const round = Number(process.argv[3] ?? 1);
  const port = Number(process.argv[4] ?? 15432);
  const outFile = process.argv[5]!;
  await runPgArm(arm, round, port, outFile);
}

import sqlite3InitModule, { type Database } from "@sqlite.org/sqlite-wasm";
import { type Doc, FILTER, LIMIT } from "./arm.ts";

const ORDER = `ORDER BY bm25(docs_fts, 5.0, 2.0, 1.0) LIMIT ${LIMIT}`;
const FILTERED = `FROM docs_fts JOIN docs d ON d.id = docs_fts.rowid WHERE docs_fts MATCH ?
  AND d.tenant_id = ${FILTER.tenant_id} AND d.status = '${FILTER.status}' AND d.year >= ${FILTER.from}`;
const ALL = "FROM docs_fts WHERE docs_fts MATCH ?";
let db: Database;
let api: Awaited<ReturnType<typeof sqlite3InitModule>>;

async function open(): Promise<void> {
  const sqlite3 = await sqlite3InitModule();
  api = sqlite3;
  // The fastest of its ways to keep a database, and it works without headers of the server.
  const pool = await sqlite3.installOpfsSAHPoolVfs({});
  db = new pool.OpfsSAHPoolDb("/docs.sqlite");
}

function fill(docs: Doc[]): void {
  db.transaction(() => {
    const insert = db.prepare("INSERT INTO docs VALUES (?, ?, ?, ?, ?, ?, ?, ?)");
    for (const d of docs) {
      insert
        .bind([d.id, d.tenant_id, d.category, d.status, d.year, d.code, d.title, d.body])
        .stepReset();
    }
    insert.finalize();
    db.exec("INSERT INTO docs_fts(docs_fts) VALUES('rebuild')");
  });
}

const operations: Record<string, (given: never) => unknown> = {
  async create() {
    await open();
    db.exec(`
      CREATE TABLE docs (id INTEGER PRIMARY KEY, tenant_id INTEGER, category TEXT, status TEXT,
        year INTEGER, code TEXT, title TEXT, body TEXT);
      CREATE VIRTUAL TABLE docs_fts USING fts5(title, code, body, content='docs', content_rowid='id',
        tokenize='porter unicode61');`);
  },
  fill,
  reopen: open,
  search([match, isFiltered]: [string, boolean]) {
    const sql = `SELECT docs_fts.rowid ${isFiltered ? FILTERED : ALL} ${ORDER}`;
    return { ids: db.selectValues(sql, [match]) };
  },
  count: ([match, isFiltered]: [string, boolean]) =>
    db.selectValue(`SELECT count(*) ${isFiltered ? FILTERED : ALL}`, [match]),
  /**
   * The database file a static site would ship. An OPFS SAH pool database cannot serialize in
   * place, so the same rows are rebuilt in a memory database and serialized from there.
   */
  payload() {
    const copy = new api.oo1.DB({ filename: ":memory:" });
    copy.exec(`
      CREATE TABLE docs (id INTEGER PRIMARY KEY, tenant_id INTEGER, category TEXT, status TEXT,
        year INTEGER, code TEXT, title TEXT, body TEXT);
      CREATE VIRTUAL TABLE docs_fts USING fts5(title, code, body, content='docs', content_rowid='id',
        tokenize='porter unicode61');`);
    const rows = db.selectObjects("SELECT * FROM docs ORDER BY id") as unknown as Doc[];
    copy.transaction(() => {
      const insert = copy.prepare("INSERT INTO docs VALUES (?, ?, ?, ?, ?, ?, ?, ?)");
      for (const d of rows) {
        insert
          .bind([d.id, d.tenant_id, d.category, d.status, d.year, d.code, d.title, d.body])
          .stepReset();
      }
      insert.finalize();
      copy.exec("INSERT INTO docs_fts(docs_fts) VALUES('rebuild')");
    });
    const bytes = api.capi.sqlite3_js_db_export(copy);
    copy.close();
    return bytes;
  },
};

globalThis.onmessage = async ({ data }: MessageEvent<{ id: number; op: string; given: never }>) => {
  try {
    postMessage({ id: data.id, value: await operations[data.op]?.(data.given) });
  } catch (e) {
    postMessage({ id: data.id, error: String(e) });
  }
};

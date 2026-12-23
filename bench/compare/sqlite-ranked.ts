// SQLite's part-of-a-word search, as any 20 matches and as the best 20 with a full count, which is
// the work TalonSearch does. usage: DOCS=1000000 bun sqlite-ranked.ts <out.json>
import { Database } from "bun:sqlite";
import fs from "node:fs";
import path from "node:path";
import { CORPUS_JSONL, measureQueryTask, runDirectory } from "./common.ts";
import { corpusLines } from "./lines.ts";
const dir = runDirectory("sqlite-ranked");
const db = new Database(path.join(dir, "s.sqlite"));
db.exec(
  "PRAGMA journal_mode = WAL; PRAGMA cache_size = -1000000; PRAGMA temp_store = MEMORY; CREATE TABLE docs (id INTEGER PRIMARY KEY, code TEXT NOT NULL, title TEXT NOT NULL); CREATE VIRTUAL TABLE docs_trigram USING fts5(title, code, content='docs', content_rowid='id', tokenize='trigram');",
);
const ins = db.prepare("INSERT INTO docs VALUES (?, ?, ?)");
let n = 0;
db.transaction(() => {
  for (const line of corpusLines(CORPUS_JSONL)) {
    const d = JSON.parse(line);
    ins.run(d.id, d.code, d.title);
    n++;
  }
})();
db.exec(
  "INSERT INTO docs_trigram(docs_trigram) VALUES('rebuild'); INSERT INTO docs_trigram(docs_trigram) VALUES('optimize'); ANALYZE;",
);
const m = `FROM docs_trigram WHERE docs_trigram MATCH '"ueen"'`;
const any = db.prepare(`SELECT rowid AS id ${m} LIMIT 20`),
  best = db.prepare(`SELECT rowid AS id ${m} ORDER BY bm25(docs_trigram, 5.0, 2.0) LIMIT 20`),
  count = db.prepare(`SELECT COUNT(*) AS c ${m}`);
const ids = (r: unknown[]) => (r as { id: number }[]).map((x) => x.id);
const a = await measureQueryTask("any 20", () => ({ supported: true, ids: ids(any.all()) }));
const b = await measureQueryTask("best 20 and count", () => ({
  supported: true,
  ids: ids(best.all()),
  totalHits: (count.get() as { c: number }).c,
}));
const out = { docs: n, any20Ms: a.p50Ms, ranked20AndCountMs: b.p50Ms, matches: b.totalHits };
console.log(JSON.stringify(out));
fs.writeFileSync(process.argv[2]!, JSON.stringify(out));
db.close();

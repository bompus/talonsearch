// Corpora of one size: JSONL, and the TSV forms PostgreSQL and Sphinx load. usage: corpus.ts <documents>
import fs from "node:fs";
import path from "node:path";
import { generateProtocolV2Corpus } from "../corpus.ts";
import { WORK_DIR } from "./common.ts";
import { corpusLines } from "./lines.ts";
const n = Number(process.argv[2]);
fs.mkdirSync(WORK_DIR, { recursive: true });
const j = path.join(WORK_DIR, `c${n}.jsonl`);
generateProtocolV2Corpus(j, n);
const pg = fs.openSync(path.join(WORK_DIR, `c${n}.tsv`), "w"),
  sp = fs.openSync(path.join(WORK_DIR, `c${n}.sphinx.tsv`), "w");
const e = (s: string) =>
    s.replace(/\\/g, "\\\\").replace(/\t/g, "\\t").replace(/\n/g, "\\n").replace(/\r/g, "\\r"),
  f = (s: string) => s.replace(/[\t\r\n]/g, " ");
let a: string[] = [],
  b: string[] = [];
const out = () => {
  fs.writeSync(pg, a.join(""));
  fs.writeSync(sp, b.join(""));
  a = [];
  b = [];
};
for (const l of corpusLines(j)) {
  const d = JSON.parse(l);
  a.push(
    `${d.id}\t${d.tenant_id}\t${e(d.category)}\t${e(d.status)}\t${d.year}\t${e(d.code)}\t${e(d.title)}\t${e(d.body)}\n`,
  );
  b.push(
    `${d.id}\t${f(d.title)}\t${f(d.code)}\t${f(d.body)}\t${d.tenant_id}\t${f(d.status)}\t${d.year}\n`,
  );
  if (a.length >= 5000) {
    out();
  }
}
out();
console.log(n, "done");

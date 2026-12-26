import fs from "node:fs";
import path from "node:path";
import {
  CORPUS_JSONL,
  ENGINES,
  TYPO,
  forBulk,
  type BulkDoc,
  measureQueryTask,
  readFreshDoc,
  requireAllDocuments,
  readTreeRssMB,
  stopProc,
  timeOnceSec,
  waitFor,
  waitForHttp,
  runDirectory,
  requireFreePort,
  startServer,
  type QueryTiming,
} from "./common.ts";
import { dirSizeBytes, dropFromCache } from "../measure.ts";
import { corpusBatches } from "./lines.ts";
import { load, save } from "./finish.ts";
const [round, port, out] = [Number(process.argv[2]), Number(process.argv[3]), process.argv[4]!];
const HOME = path.join(ENGINES, "elasticsearch-9.6.0");
const run = runDirectory(`es-r${round}`);
fs.mkdirSync(path.join(run, "data"));
await requireFreePort(port);
fs.cpSync(path.join(HOME, "config"), path.join(run, "config"), { recursive: true });
fs.writeFileSync(
  path.join(run, "config/elasticsearch.yml"),
  `path.data: ${run}/data\npath.logs: ${run}/logs\nhttp.port: ${port}\nhttp.host: 127.0.0.1\ntransport.host: 127.0.0.1\ndiscovery.type: single-node\nxpack.security.enabled: false\nxpack.ml.enabled: false\ningest.geoip.downloader.enabled: false\ncluster.routing.allocation.disk.threshold_enabled: false\n`,
);
const start = () =>
  startServer(path.join(HOME, "bin/elasticsearch"), [], {
    stdio: "ignore",
    env: {
      ...process.env,
      ES_PATH_CONF: path.join(run, "config"),
      ES_JAVA_OPTS: "-Xms16g -Xmx16g",
      ES_JAVA_HOME: "",
    },
  });
let proc = start();
const base = `http://127.0.0.1:${port}`;
const j = async (m: string, p: string, body?: unknown, type = "application/json"): Promise<any> => {
  const r = await fetch(base + p, {
    method: m,
    headers: { "Content-Type": type },
    body: body === undefined ? undefined : typeof body === "string" ? body : JSON.stringify(body),
  });
  const t = await r.text();
  if (!r.ok) {
    throw new Error(`${m} ${p}: ${t.slice(0, 500)}`);
  }
  return t ? JSON.parse(t) : {};
};
try {
  await waitForHttp(`${base}/_cluster/health?wait_for_status=yellow&timeout=60s`, proc);
  const text = { type: "text", analyzer: "english" };
  await j("PUT", "/docs", {
    settings: { number_of_shards: 1, number_of_replicas: 0, refresh_interval: "-1" },
    mappings: {
      properties: {
        id: { type: "long" },
        tenant_id: { type: "integer" },
        category: { type: "keyword" },
        status: { type: "keyword" },
        year: { type: "integer" },
        title: { ...text, copy_to: "tc" },
        code: { type: "text", copy_to: "tc" },
        body: text,
        tc: { type: "wildcard" },
      },
    },
  });
  const totalSec = await timeOnceSec("build", async () => {
    await load(corpusBatches(CORPUS_JSONL, 5000), 8, async (b) => {
      const r = await j(
        "POST",
        "/docs/_bulk?filter_path=errors,items.*.error",
        b.map((l) => `{"index":{"_id":"${l.slice(6, l.indexOf(","))}"}}\n${l}\n`).join(""),
        "application/x-ndjson",
      );
      if (r.errors) {
        throw new Error(`rejected: ${JSON.stringify(r.items).slice(0, 500)}`);
      }
    });
    await j("POST", "/docs/_refresh");
    await j("POST", "/docs/_flush");
  });
  const merged = async () =>
    (await j("GET", "/docs/_stats/merge"))._all.primaries.merges.current === 0;
  await waitFor("the merges", proc, merged, 1000);
  await j("POST", "/docs/_flush");
  const n = (await j("GET", "/docs/_count")).count;
  requireAllDocuments(n);
  const built = readTreeRssMB(proc.pid!);
  const mb = Number((dirSizeBytes(path.join(run, "data")) / 1048576).toFixed(2));
  await j("PUT", "/docs/_settings", {
    // A write does not wait for the disk.
    index: { refresh_interval: "1s", translog: { durability: "async" } },
  });
  const at = performance.now();
  await stopProc(proc);
  dropFromCache(run);
  proc = start();
  await waitForHttp(`${base}/_cluster/health/docs?wait_for_status=yellow&timeout=600s`, proc);
  const restartSec = Number(((performance.now() - at) / 1000).toFixed(1));
  const q: Record<string, QueryTiming> = {};
  const mm = (query: string, extra = {}) => ({
    multi_match: { query, fields: ["title^5", "code^2", "body"], ...extra },
  });
  const run1 = async (name: string, query: unknown, extra = {}, exact = false) => {
    q[name] = await measureQueryTask(
      name,
      async () => {
        const r = await j("POST", "/docs/_search?request_cache=false", {
          size: 20,
          _source: false,
          track_total_hits: false,
          query,
          ...extra,
        });
        return {
          supported: true,
          ids: r.hits.hits.map((h: any) => Number(h._id)),
          sampleSnippet: r.hits.hits[0]?.highlight?.body?.[0],
        };
      },
      exact
        ? { countFn: async () => (await j("POST", "/docs/_count", { query })).count }
        : undefined,
    );
  };
  await run1("Q1_keyword_common", mm("overtime"));
  await run1("Q2_stemming", mm("nurses"), {}, true);
  await run1("Q3_boolean_or", mm("family leave", { operator: "or" }));
  await run1("Q4_phrase", mm("paid family leave", { type: "phrase" }));
  await run1(
    "Q5_infix_admin",
    { wildcard: { tc: { value: "*ueen*", case_insensitive: true } } },
    {},
    true,
  );
  await run1("Q6_rare_term", mm("subpoena"), {}, true);
  await run1(
    "Q7_filtered_acl",
    {
      bool: {
        must: mm("handbook"),
        filter: [
          { term: { tenant_id: 7 } },
          { term: { status: "active" } },
          { range: { year: { gte: 2023 } } },
        ],
      },
    },
    {},
    true,
  );
  await run1("Q8_typo_fuzzy", mm(TYPO, { fuzziness: 1 }));
  await run1("Q9_snippet", mm("registered nurse", { type: "phrase" }), {
    highlight: {
      pre_tags: ["<mark>"],
      post_tags: ["</mark>"],
      fields: { body: { number_of_fragments: 1 } },
    },
  });
  const m = readTreeRssMB(proc.pid!);
  let seq = 0;
  const find = async (token: string): Promise<number[]> => {
    const r = await j("POST", "/docs/_search", {
      size: 5,
      _source: false,
      track_total_hits: false,
      query: { match: { body: token } },
    });
    return r.hits.hits.map((h: any) => Number(h._id));
  };
  const writeMany = async (docs: BulkDoc[]) => {
    const body = docs.map((d) => `{"index":{"_id":"${d.id}"}}\n${JSON.stringify(d)}\n`).join("");
    const r = await j("POST", "/docs/_bulk?filter_path=errors", body, "application/x-ndjson");
    if (r.errors) {
      throw new Error("a bulk write was rejected");
    }
  };
  forBulk(proc.pid!, writeMany, async (token) => {
    await j("POST", "/docs/_refresh");
    return find(token);
  });
  q.Q10_live_freshness = await measureQueryTask("Q10", async () => {
    const d = readFreshDoc(++seq);
    const { token, ...doc } = d;
    await j("PUT", `/docs/_doc/${d.id}?refresh=true`, doc);
    if ((await find(token)).length !== 1) {
      throw new Error("not found");
    }
    return { supported: true, ids: [d.id], totalHits: 1 };
  });
  save(out, {
    arm: "elasticsearch",
    version: "Elasticsearch 9.6.0",
    round,
    mode: `heap 16g, 1 shard; ${n} documents`,
    build: {
      totalSec,
      indexDiskMB: mb,
      totalDiskMB: mb,
      peakRssMB: Math.max(built.hwmMB, m.hwmMB),
      steadyRssMB: m.rssMB,
      ownMB: m.ownMB,
      restartSec,
    },
    queries: q,
  });
} finally {
  await stopProc(proc);
}

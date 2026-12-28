// How each engine is started, loaded and asked. README.md lists the settings and why.
import { execFileSync, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import mysql from "mysql2/promise";
import { TalonNativeIndex } from "../../packages/talonsearch/src/native-bun.ts";
import { nativeLibFilename } from "../../packages/talonsearch/src/native-core.ts";
import type { DocInput } from "../../packages/talonsearch/src/types.ts";
import pkg from "../../packages/talonsearch/package.json";
import {
  ENGINES as DIR,
  requireFreePort,
  socketDirectory,
  startServer,
  waitFor,
  waitForHttp,
  waitForSocket,
} from "../compare/common.ts";
import { ensureReleaseNative } from "../measure.ts";

/** `any`: a document needs one of the words. `all`: it needs each. */
export type Form = "any" | "all";

export interface Question {
  collection: string;
  text: string;
  /** Forum the search is limited to; 0 searches everything. */
  customer: number;
  form: Form;
  /** Whether the engine's handling of typos is on. */
  typos: boolean;
}

export interface Engine {
  version: string;
  /** The server, unless the engine runs in this process. */
  server?: ChildProcess;
  /** The forms that it has with typos. */
  forms: Form[];
  /** Reads a file with one document in a line, and says how many documents there are then. */
  load(collection: string, file: string): Promise<number>;
  /** For an engine that has this as a setting of the index, not of a search. */
  setTypos?(collection: string, on: boolean): Promise<void>;
  /** The IDs of the first ten documents. */
  ask(question: Question): Promise<number[]>;
}

const PORT = 19741;
const BASE = `http://127.0.0.1:${PORT}`;

function* batches(file: string, size: number): Generator<string[]> {
  const lines = fs.readFileSync(file, "utf8").split("\n").filter(Boolean);
  for (let i = 0; i < lines.length; i += size) {
    yield lines.slice(i, i + size);
  }
}

/** Sends JSON, or a text as it is, and reads the JSON answer. An error status is an error. */
function client(headers: Record<string, string> = {}) {
  return async (method: string, url: string, body?: unknown): Promise<any> => {
    const isText = typeof body === "string";
    const type = isText ? "application/x-ndjson" : "application/json";
    const res = await fetch(BASE + url, {
      method,
      headers: { "Content-Type": type, ...headers },
      body: body === undefined || isText ? body : JSON.stringify(body),
      signal: AbortSignal.timeout(600_000),
    });
    const text = await res.text();
    if (!res.ok) {
      throw new Error(`${method} ${url}: ${res.status} ${text.slice(0, 300)}`);
    }
    // Typesense answers an import with one line for each document.
    return text.startsWith("{") && !text.includes("}\n{") ? JSON.parse(text) : text;
  };
}

async function talonsearch(run: string): Promise<Engine> {
  const given = process.env["TALONSEARCH_LIB_PATH"];
  if (!given) {
    ensureReleaseNative();
  }
  const root = path.join(import.meta.dir, "../..");
  const libPath = given ?? path.join(root, "target/release", nativeLibFilename());
  const git = (...args: string[]) =>
    execFileSync("git", args, { cwd: root, encoding: "utf8" }).trim();
  const open = new Map<string, TalonNativeIndex>();
  return {
    version: `${pkg.version} (${git("rev-parse", "--short=8", "HEAD")})`,
    forms: ["any", "all"],
    load(name, file) {
      const index = TalonNativeIndex.buildAndOpen<DocInput>(file, path.join(run, name), {
        schema: { fields: { title: "title", body: "text", tenant_id: "customer" } },
        threads: 8,
        libPath,
      });
      open.set(name, index);
      return Promise.resolve(index.search("*", { limit: 1, need_exact_total: true }).total_hits);
    },
    ask({ collection, text, customer, form, typos }) {
      const options = {
        limit: 10,
        ...(customer > 0 && { filter: { tenant_id: customer } }),
        ...(typos && { allow_typos: true }),
      };
      const query = form === "all" ? text.split(" ").join(" AND ") : text;
      const found = open.get(collection)!.search(query, options);
      return Promise.resolve(found.hits.map((h) => Number(h.id)));
    },
  };
}

async function meilisearch(run: string): Promise<Engine> {
  const key = "bench-meilisearch-master-key-123456";
  const call = client({ Authorization: `Bearer ${key}` });
  const server = startServer(
    path.join(DIR, "meilisearch/meilisearch"),
    [
      `--db-path=${run}/data`,
      `--http-addr=127.0.0.1:${PORT}`,
      `--master-key=${key}`,
      "--env=production",
      "--no-analytics",
      "--max-indexing-memory=4GiB",
      "--max-indexing-threads=8",
      "--http-payload-size-limit=1GiB",
    ],
    { stdio: "ignore", cwd: run },
  );
  await waitForHttp(`${BASE}/health`, server);
  const task = async (started: Promise<{ taskUid: number }>) => {
    const { taskUid } = await started;
    await waitFor(`Meilisearch task ${taskUid}`, server, async () => {
      const { status, error } = await call("GET", `/tasks/${taskUid}`);
      if (status === "failed" || status === "canceled") {
        throw new Error(`Meilisearch task ${taskUid}: ${JSON.stringify(error)}`);
      }
      return status === "succeeded";
    });
  };
  return {
    version: (await call("GET", "/version")).pkgVersion,
    server,
    forms: ["any", "all"],
    async load(name, file) {
      await task(call("POST", "/indexes", { uid: name, primaryKey: "id" }));
      const settings = {
        searchableAttributes: ["title", "body"],
        filterableAttributes: ["tenant_id"],
        localizedAttributes: [{ attributePatterns: ["title", "body"], locales: ["eng"] }],
      };
      await task(call("PATCH", `/indexes/${name}/settings`, settings));
      for (const lines of batches(file, 50_000)) {
        await task(call("POST", `/indexes/${name}/documents`, lines.join("\n")));
      }
      return (await call("GET", `/indexes/${name}/stats`)).numberOfDocuments;
    },
    setTypos: (name, enabled) =>
      task(call("PATCH", `/indexes/${name}/settings`, { typoTolerance: { enabled } })),
    async ask({ collection, text, customer, form }) {
      const found = await call("POST", `/indexes/${collection}/search`, {
        q: text,
        limit: 10,
        attributesToRetrieve: ["id"],
        matchingStrategy: form === "all" ? "all" : "last",
        ...(customer > 0 && { filter: `tenant_id = ${customer}` }),
      });
      return found.hits.map((h: { id: number }) => h.id);
    },
  };
}

async function typesense(run: string): Promise<Engine> {
  const key = "bench";
  const call = client({ "X-TYPESENSE-API-KEY": key });
  const server = startServer(
    path.join(DIR, "typesense/typesense-server"),
    [
      `--data-dir=${run}/data`,
      `--api-key=${key}`,
      "--api-address=127.0.0.1",
      `--api-port=${PORT}`,
      "--enable-cors=false",
    ],
    { stdio: "ignore" },
  );
  await waitForHttp(`${BASE}/health`, server);
  return {
    version: (await call("GET", "/debug")).version,
    server,
    forms: ["any", "all"],
    async load(name, file) {
      const fields = [
        { name: "tenant_id", type: "int32", optional: true },
        { name: "title", type: "string", stem: true },
        { name: "body", type: "string", stem: true },
      ];
      await call("POST", "/collections", { name, fields });
      for (const lines of batches(file, 20_000)) {
        // Its IDs are texts.
        const docs = lines.map((line) => line.replace(/^\{"id":(\d+)/, '{"id":"$1"'));
        const answer = await call(
          "POST",
          `/collections/${name}/documents/import?action=create&batch_size=1000`,
          docs.join("\n"),
        );
        if (JSON.stringify(answer).includes('success\\":false')) {
          throw new Error(`Typesense refused a document: ${String(answer).slice(0, 300)}`);
        }
      }
      return (await call("GET", `/collections/${name}`)).num_documents;
    },
    async ask({ collection, text, customer, form, typos }) {
      const search = {
        collection,
        q: text,
        query_by: "title,body",
        per_page: 10,
        include_fields: "id",
        highlight_fields: "none",
        highlight_full_fields: "none",
        ...(form === "all" && { drop_tokens_threshold: 0 }),
        ...(!typos && { num_typos: 0 }),
        ...(customer > 0 && { filter_by: `tenant_id:=${customer}` }),
      };
      const [found] = (await call("POST", "/multi_search", { searches: [search] })).results;
      if (found.error) {
        throw new Error(`Typesense: ${found.error}`);
      }
      return found.hits.map((h: { document: { id: string } }) => Number(h.document.id));
    },
  };
}

async function elasticsearch(run: string): Promise<Engine> {
  const home = path.join(DIR, "elasticsearch-9.6.0");
  fs.cpSync(`${home}/config`, `${run}/config`, { recursive: true });
  fs.writeFileSync(
    `${run}/config/elasticsearch.yml`,
    `path.data: ${run}/data
path.logs: ${run}/logs
http.port: ${PORT}
http.host: 127.0.0.1
transport.host: 127.0.0.1
discovery.type: single-node
xpack.security.enabled: false
xpack.ml.enabled: false
ingest.geoip.downloader.enabled: false
cluster.routing.allocation.disk.threshold_enabled: false
`,
  );
  const call = client();
  const server = startServer(`${home}/bin/elasticsearch`, [], {
    stdio: "ignore",
    env: {
      ...process.env,
      ES_PATH_CONF: `${run}/config`,
      ES_JAVA_OPTS: "-Xms3g -Xmx3g",
      ES_JAVA_HOME: "",
    },
  });
  await waitForHttp(`${BASE}/_cluster/health?wait_for_status=yellow&timeout=60s`, server);
  return {
    version: (await call("GET", "/")).version.number,
    server,
    forms: ["any", "all"],
    async load(name, file) {
      const text = { type: "text", analyzer: "english" };
      await call("PUT", `/${name}`, {
        settings: { number_of_shards: 1, number_of_replicas: 0, refresh_interval: "-1" },
        mappings: {
          properties: {
            id: { type: "long" },
            tenant_id: { type: "integer" },
            year: { type: "integer" },
            title: text,
            body: text,
          },
        },
      });
      for (const lines of batches(file, 500)) {
        const id = (line: string) => /^\{"id":(\d+)/.exec(line)?.[1];
        const body = lines.map((line) => `{"index":{"_id":"${id(line)}"}}\n${line}\n`).join("");
        if ((await call("POST", `/${name}/_bulk?filter_path=errors`, body)).errors) {
          throw new Error("Elasticsearch refused a document");
        }
      }
      await call("POST", `/${name}/_refresh`);
      return (await call("GET", `/${name}/_count`)).count;
    },
    async ask({ collection, text, customer, form, typos }) {
      const one = (query: string) => ({
        multi_match: { query, fields: ["title", "body"], ...(typos && { fuzziness: "AUTO" }) },
      });
      const found = await call("POST", `/${collection}/_search`, {
        size: 10,
        _source: false,
        query: {
          bool: {
            // Its own `operator: and` wants all words in one field.
            must: form === "all" ? text.split(" ").map(one) : [one(text)],
            ...(customer > 0 && { filter: [{ term: { tenant_id: customer } }] }),
          },
        },
      });
      return found.hits.hits.map((h: { _id: string }) => Number(h._id));
    },
  };
}

async function manticore(run: string): Promise<Engine> {
  const usr = path.join(DIR, "manticore/usr");
  const socketPath = path.join(socketDirectory(), "s");
  fs.writeFileSync(
    `${run}/manticore.conf`,
    `searchd {
  listen = ${socketPath}:mysql41
  listen = 127.0.0.1:${PORT}:http
  log = ${run}/searchd.log
  pid_file = ${run}/searchd.pid
  data_dir = ${run}/data
  binlog_path = ${run}/data
  network_timeout = 30
  threads = 8
  buddy_path = ${usr}/bin/manticore-executor -n ${usr}/share/manticore/modules/manticore-buddy/src/main.php --disable-telemetry
}
`,
  );
  const bin = `${usr}/bin/searchd`;
  const env = {
    ...process.env,
    MANTICORE_TELEMETRY: "0",
    TELEMETRY: "0",
    FULL_SHARE_DIR: `${usr}/share/manticore`,
  };
  const server = startServer(bin, ["-c", `${run}/manticore.conf`, "--nodetach"], {
    stdio: "ignore",
    env,
  });
  await waitForSocket(socketPath, server);
  // The typo search is in a second program that the server starts.
  const log = () => fs.readFileSync(`${run}/searchd.log`, "utf8");
  await waitFor("Buddy", server, () => Promise.resolve(log().includes("[BUDDY] started")));
  const pool = mysql.createPool({ socketPath, database: "Manticore", connectionLimit: 8 });
  const rows = async (sql: string) => (await pool.query(sql))[0] as Record<string, unknown>[];
  const quoted = (text: string) => `'${text.replace(/[\\']/g, "\\$&")}'`;
  const version = execFileSync(bin, ["--version"], { encoding: "utf8", env });
  return {
    version: /^Manticore (\S+)/m.exec(version)?.[1] ?? "unknown",
    server,
    // With typos, `|` between the words gives what all words give.
    forms: ["all"],
    async load(name, file) {
      await rows(
        `CREATE TABLE ${name} (title text indexed, body text indexed, tenant_id uint) morphology='stem_en' min_infix_len='2' expand_keywords='1' rt_mem_limit='512M'`,
      );
      for (const lines of batches(file, 500)) {
        const values = lines.map((line) => {
          const d = JSON.parse(line) as Record<"title" | "body", string> &
            Record<"id" | "tenant_id", number | undefined>;
          return `(${d.id},${quoted(d.title)},${quoted(d.body)},${d.tenant_id ?? 0})`;
        });
        await rows(`INSERT INTO ${name} (id,title,body,tenant_id) VALUES ${values.join(",")}`);
      }
      return Number((await rows(`SELECT COUNT(*) AS n FROM ${name}`))[0]?.["n"]);
    },
    async ask({ collection, text, customer, typos }) {
      const where = customer > 0 ? ` AND tenant_id = ${customer}` : "";
      const option = typos ? " OPTION fuzzy=1" : "";
      const found = await rows(
        `SELECT id FROM ${collection} WHERE MATCH(${quoted(text)})${where} LIMIT 10${option}`,
      );
      return found.map((r) => Number(r["id"]));
    },
  };
}

/** Each starts with an empty directory, which is deleted afterwards. */
export const ENGINES: Record<string, (run: string) => Promise<Engine>> = {
  talonsearch,
  elasticsearch,
  manticore,
  meilisearch,
  typesense,
};

export async function startEngine(name: string, run: string): Promise<Engine> {
  const start = ENGINES[name];
  if (!start) {
    throw new Error(`there is no engine ${name}; use ${Object.keys(ENGINES).join(", ")}`);
  }
  await requireFreePort(PORT);
  fs.mkdirSync(path.join(run, "data"), { recursive: true });
  return start(run);
}

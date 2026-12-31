/**
 * Times search engines that run in a browser, on the documents of the other benchmarks:
 *
 *   bun run build:pkg && bun run build:wasm && bun scripts/ensure-native.mjs
 *   bun bench/browser/run.ts --docs 1000,10000 --rounds 3
 *
 * `--engines` takes some of talonsearch, talonsearch-bundle, minisearch, orama and sqlite,
 * and `talonsearch@<folder>` for another build of the package. The bundle engine downloads a
 * `.tsb` that this script builds from the same documents with the native library (the last
 * command above), as `talonsearch index-site --out` would at deploy time. `--browsers` takes
 * some of chromium, firefox and webkit, which
 * `bun node_modules/playwright-core/cli.js install chromium firefox webkit` downloads. `--out` writes all
 * results as JSON. The engines take turns, and each round starts the browser anew with nothing kept.
 * Memory is what the browser's processes hold more than with an empty page, read on Linux only.
 * The harness (harness.js, with Tinybench) loads each arm but is not counted in runtime sizes;
 * payload summaries are per corpus size and engine, with the compressed size kept on every run.
 */
import fs from "node:fs";
import path from "node:path";
import { parseArgs } from "node:util";
import { brotliCompressSync } from "node:zlib";
import { type BrowserType, type Page, chromium, firefox, webkit } from "playwright-core";
import { TalonNativeIndex } from "../../packages/talonsearch/src/native.ts";
import { CORPUS_FIELDS, generateProtocolV2Corpus } from "../corpus.ts";
import type { Doc } from "./arm.ts";
import type { Filled, Measures, Visit } from "./measure.ts";

declare const measures: Measures;

const root = path.resolve(import.meta.dir, "../..");
const { values: given } = parseArgs({
  options: {
    engines: { type: "string", default: "talonsearch,minisearch,orama,sqlite" },
    browsers: { type: "string", default: "chromium,firefox,webkit" },
    docs: { type: "string", default: "10000" },
    rounds: { type: "string", default: "3" },
    out: { type: "string" },
  },
});
const engines = given.engines.split(",");
const sizes = given.docs.split(",").map(Number);
const kinds: Record<string, BrowserType | undefined> = { chromium, firefox, webkit };

fs.mkdirSync(path.join(root, "tmp"), { recursive: true });
const work = fs.mkdtempSync(path.join(root, "tmp/browser-bench-"));

function corpus(count: number): string {
  const lines = path.join(work, `${count}.jsonl`);
  generateProtocolV2Corpus(lines, count);
  return `[${fs.readFileSync(lines, "utf8").trimEnd().replaceAll("\n", ",")}]`;
}

/** The files of one engine, as a site would have them. */
async function filesOf(engine: string): Promise<Map<string, Uint8Array<ArrayBuffer>>> {
  const [name = "", dist = path.join(root, "packages/talonsearch/dist")] = engine.split("@");
  const built = await Bun.build({
    entrypoints: ["harness", `arm-${name}`, ...(name === "sqlite" ? ["sqlite-worker"] : [])].map(
      (file) => path.join(import.meta.dir, `${file}.ts`),
    ),
    target: "browser",
    minify: true,
    naming: "[name].[ext]",
  });
  const files = new Map<string, Uint8Array<ArrayBuffer>>();
  for (const output of built.outputs) {
    files.set(path.basename(output.path), new Uint8Array(await output.arrayBuffer()));
  }
  const copied = {
    talonsearch: dist,
    "talonsearch-bundle": dist,
    sqlite: path.join(root, "node_modules/@sqlite.org/sqlite-wasm/dist"),
  }[name];
  for (const file of copied ? fs.readdirSync(copied, { recursive: true, encoding: "utf8" }) : []) {
    if (/\.(js|mjs|wasm)$/.test(file)) {
      files.set(
        file.replaceAll("\\", "/"),
        new Uint8Array(fs.readFileSync(path.join(copied!, file))),
      );
    }
  }
  return files;
}

/** What the processes that this one started hold, with shared pages counted once. */
function browserBytes(): number {
  const parents = new Map<number, number>();
  for (const pid of fs.readdirSync("/proc").filter((name) => /^\d+$/.test(name))) {
    try {
      const stat = fs.readFileSync(`/proc/${pid}/stat`, "utf8");
      parents.set(Number(pid), Number(stat.slice(stat.lastIndexOf(")") + 4).split(" ")[0]));
    } catch {
      // It has ended.
    }
  }
  let bytes = 0;
  for (const pid of parents.keys()) {
    let at: number | undefined = parents.get(pid);
    while (at && at !== process.pid) {
      at = parents.get(at);
    }
    if (at) {
      try {
        const rollup = fs.readFileSync(`/proc/${pid}/smaps_rollup`, "utf8");
        bytes += Number(/^Pss:\s+(\d+)/m.exec(rollup)?.[1] ?? 0) * 1024;
      } catch {
        // It has ended, or is one that nobody may look into.
      }
    }
  }
  return bytes;
}

const files = new Map<string, Map<string, Uint8Array<ArrayBuffer>>>();
for (const engine of engines) {
  files.set(engine, await filesOf(engine));
}
let documents = "";
const loaded = new Map<string, Set<string>>(engines.map((engine) => [engine, new Set()]));
const types: Record<string, string> = {
  ".js": "text/javascript",
  ".mjs": "text/javascript",
  ".wasm": "application/wasm",
};
const server = Bun.serve({
  port: 0,
  hostname: "127.0.0.1",
  fetch(request) {
    // Such a page has clocks of 0.005 ms, not of 0.1 or 1.
    const headers = {
      "cross-origin-opener-policy": "same-origin",
      "cross-origin-embedder-policy": "require-corp",
      "cache-control": "max-age=3600",
    };
    const [, at = "", ...parts] = new URL(request.url).pathname.split("/");
    const file = parts.join("/");
    const engine = engines[Number(at)] ?? "";
    if (file === "") {
      const arm = `<script type="module" src="harness.js"></script>`;
      const html = `<!doctype html><title>Engine</title>${at === "empty" ? "" : arm}`;
      return new Response(html, { headers: { ...headers, "content-type": "text/html" } });
    }
    if (file === "docs.json") {
      return new Response(documents, { headers: { ...headers, "cache-control": "no-store" } });
    }
    const bytes = files.get(engine)?.get(file);
    if (!bytes) {
      return new Response("not found", { status: 404, headers });
    }
    // The bundle is the payload, and harness.js is bench-only code: neither is engine runtime.
    if (file !== "search.tsb" && file !== "harness.js") {
      loaded.get(engine)?.add(file);
    }
    const type = types[path.extname(file)] ?? "application/octet-stream";
    return new Response(bytes, { headers: { ...headers, "content-type": type } });
  },
});

interface Run extends Filled {
  browser: string;
  engine: string;
  docs: number;
  round: number;
  /** Bytes at each visit but the last one, whose many searches leave more behind than usual ones. */
  memory: number[];
  /** Each in a browser that was started again. Only the last one also searches. */
  visits: Visit[];
}
interface Failed {
  browser: string;
  engine: string;
  docs: number;
  round: number;
  error: string;
}
const VISITS = 3;

async function inBrowser<T>(
  kind: BrowserType,
  profile: string,
  work: (page: Page) => Promise<T>,
): Promise<T> {
  // WebKit has files for SQLite only in a profile on the disk.
  const context = await kind.launchPersistentContext(profile);
  try {
    return await work(await context.newPage());
  } finally {
    await context.close();
  }
}

async function start(page: Page, engine: number): Promise<void> {
  const arm = `arm-${engines[engine]!.split("@")[0]}.js`;
  await page.goto(`${server.url}${engine}/?arm=${arm}`);
  await page.waitForFunction(() => "measures" in globalThis, null, { timeout: 20_000 });
}

async function measure(
  kind: BrowserType,
  engine: number,
): Promise<Pick<Run, "start" | "fill" | "visits" | "memory">> {
  const profile = fs.mkdtempSync(path.join(work, "profile-"));
  const filled = await inBrowser(kind, profile, async (page) => {
    await start(page, engine);
    return page.evaluate(() => measures.fill());
  });
  const visits: Visit[] = [];
  const memory: number[] = [];
  for (let visit = 1; visit <= VISITS; visit++) {
    await inBrowser(kind, profile, async (page) => {
      await page.goto(`${server.url}empty/`);
      const before = browserBytes();
      await start(page, engine);
      visits.push(await page.evaluate((last) => measures.visit(last), visit === VISITS));
      if (before > 0 && visit < VISITS) {
        // So that the browser can clear up what it read.
        await Bun.sleep(1000);
        memory.push(browserBytes() - before);
      }
    });
  }
  fs.rmSync(profile, { recursive: true, force: true });
  return { ...filled, visits, memory };
}

const runs: Run[] = [];
const failed: Failed[] = [];
const versions: Record<string, string> = {};

/** The `.tsb` for one size, built once from the same documents the page downloads. */
function bundleFor(engine: string, docs: number): void {
  const dir = path.join(work, `bundle-${docs}`);
  const native = TalonNativeIndex.createEmpty<Doc, number>(dir, {
    schema: { fields: CORPUS_FIELDS },
  });
  native.upsert(JSON.parse(documents) as Doc[]);
  const bundlePath = path.join(work, `search-${docs}.tsb`);
  const { bytes } = native.writeBundle(bundlePath);
  native.close();
  files.get(engine)!.set("search.tsb", new Uint8Array(fs.readFileSync(bundlePath)));
  console.log(`bundle ${engine} for ${docs} documents: ${bytes} bytes`);
}

for (const docs of sizes) {
  documents = corpus(docs);
  for (const engine of engines) {
    if (engine.split("@")[0] === "talonsearch-bundle") {
      bundleFor(engine, docs);
    }
  }
  for (const name of given.browsers.split(",")) {
    const kind = kinds[name];
    if (!kind) {
      throw new Error(`--browsers names an unknown browser: ${name}`);
    }
    const browser = await kind.launch();
    versions[name] = browser.version();
    await browser.close();
    for (let round = 0; round < Number(given.rounds); round++) {
      for (let i = 0; i < engines.length; i++) {
        const at = (i + round) % engines.length;
        const label = { browser: name, engine: engines[at]!, docs, round };
        try {
          runs.push({ ...label, ...(await measure(kind, at)) });
        } catch (e) {
          failed.push({ ...label, error: String(e).split("\n")[0] ?? "" });
        }
      }
    }
  }
}
await server.stop(true);
fs.rmSync(work, { recursive: true, force: true });

/** The median, with the least and the most. */
function middle(values: number[], digits = 1): string {
  const sorted = values.toSorted((a, b) => a - b);
  const text = (n: number | undefined): string => (n ?? 0).toFixed(digits);
  return sorted.length === 0
    ? "-"
    : `${text(sorted[Math.floor(sorted.length / 2)])} (${text(sorted[0])} to ${text(sorted.at(-1))})`;
}
const MIB = 1 << 20;
const sizeOf = Object.fromEntries(
  engines.map((engine) => {
    const parts = [...(loaded.get(engine) ?? [])].map((file) => files.get(engine)!.get(file)!);
    const raw = parts.reduce((sum, part) => sum + part.length, 0);
    const compressed = parts.reduce((sum, part) => sum + brotliCompressSync(part).length, 0);
    return [engine, { raw, compressed }];
  }),
);
console.table(sizeOf);
const payloadOf = Object.fromEntries(
  sizes.flatMap((docs) =>
    engines.map((engine) => {
      const encoded = runs.find(
        (run) => run.engine === engine && run.docs === docs && run.payload,
      )?.payload;
      const key = `${docs} ${engine}`;
      if (!encoded) {
        return [key, null];
      }
      const bytes = Buffer.from(encoded, "base64");
      return [key, { raw: bytes.length, compressed: brotliCompressSync(bytes).length }];
    }),
  ),
);
console.table(payloadOf);
const groups = Map.groupBy(runs, (run) => [run.docs, run.browser, run.engine].join(" "));
console.table(
  Object.fromEntries(
    [...groups].map(([label, group]) => {
      const visits = group.flatMap((run) => run.visits);
      const bytes = group.flatMap((run) => run.memory);
      return [
        label,
        {
          "start ms": middle(group.map((run) => run.start)),
          "fill ms": middle(
            group.map((run) => run.fill),
            0,
          ),
          "next visit ms": middle(
            visits.map((visit) => visit.reopen),
            0,
          ),
          "memory MiB": middle(bytes.map((n) => n / MIB)),
        },
      ];
    }),
  ),
);
console.table(
  Object.fromEntries(
    [...groups].map(([label, group]) => {
      const searches = group.flatMap((run) => run.visits.at(-1)?.searches ?? []);
      const names = Object.keys(searches[0] ?? {}) as (keyof Visit["searches"])[];
      return [
        label,
        Object.fromEntries(
          names.map((name) => {
            const times = searches.flatMap((of) => of[name]?.ms ?? []);
            return [name, `${middle(times, 2)}, ${searches[0]?.[name]?.total} found`];
          }),
        ),
      ];
    }),
  ),
);
for (const failure of failed) {
  console.log("FAILED", JSON.stringify(failure));
}
if (given.out) {
  // Payloads are summarized in `payloads`; keeping every copy would multiply the file.
  const saved = runs.map(({ payload, ...run }) => {
    const bytes = payload ? Buffer.from(payload, "base64") : undefined;
    return {
      ...run,
      payloadBytes: bytes?.length,
      payloadCompressedBytes: bytes ? brotliCompressSync(bytes).length : undefined,
    };
  });
  fs.writeFileSync(
    given.out,
    JSON.stringify({ versions, sizes: sizeOf, payloads: payloadOf, runs: saved, failed }, null, 1),
  );
}
process.exit(failed.length > 0 ? 1 : 0);

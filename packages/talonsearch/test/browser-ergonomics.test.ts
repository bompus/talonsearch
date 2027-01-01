import { afterEach, describe, expect, test } from "bun:test";
import { searchBody } from "../src/batch.ts";
import type {
  AnyDoc,
  BrowserStatsResponse,
  CompleteOptions,
  DocId,
  IdsOptions,
  IdsQuery,
  IndexSchema,
  MatchingIds,
  MultiSearchItem,
  SearchRequest,
  SearchResponse,
  SimpleSearchOptions,
  SyncOptions,
  SyncReport,
} from "../src/types.ts";

interface BrowserOpenOpts {
  schema?: IndexSchema;
  wasmUrl?: string | URL;
  workerUrl?: string | URL;
  wasmModule?: WebAssembly.Module;
  worker?: boolean;
  cjk?: boolean;
}

interface BrowserIndexLike {
  upsert(docs: AnyDoc | Iterable<AnyDoc>): Promise<number>;
  sync(docs: Iterable<AnyDoc>, opts?: SyncOptions): Promise<SyncReport>;
  persist(): Promise<void>;
  search(query: string, opts?: SimpleSearchOptions): Promise<SearchResponse<AnyDoc, DocId>>;
  searchStructured(request: SearchRequest): Promise<SearchResponse<AnyDoc, DocId>>;
  msearch(
    requests: MultiSearchItem[],
    opts?: { signal?: AbortSignal },
  ): Promise<{ results: SearchResponse<AnyDoc, DocId>[] }>;
  searchIds(query: string | IdsQuery, opts?: IdsOptions): Promise<MatchingIds<DocId>>;
  complete(query: string, opts?: CompleteOptions): Promise<string[]>;
  stats(): Promise<BrowserStatsResponse>;
  close(): void;
}

interface BrowserIndexStatic {
  openOrCreate(name: string, opts?: BrowserOpenOpts): Promise<BrowserIndexLike>;
  createEmpty(opts?: BrowserOpenOpts): Promise<BrowserIndexLike>;
  openBundle(source: string, opts?: { cjk?: boolean }): Promise<BrowserIndexLike>;
}

type Question =
  | {
      op: "open";
      name: string | undefined;
      schema: string | undefined;
      wasmUrl?: string;
      wasmModule?: WebAssembly.Module;
    }
  | { op: "read"; command: string }
  | { op: "ids"; request: string }
  | { op: "write"; command: string }
  | { op: "update"; command: string }
  | { op: "sync_docs"; sync: number; docs: string }
  | { op: "sync"; sync: number; filter: string; allowEmpty: boolean }
  | { op: "sync_end"; sync: number }
  | { op: "persist" }
  | { op: "memory" };

type Asked = Question & { id: number };
type Told =
  | { id: number; ok: true; value: unknown }
  | { id: number; ok: false; error: string; code: string | undefined };

// Dynamic path avoids pulling browser-only DOM types (indexedDB, IDB*) into root tsconfig.json.
const browserModulePath = "../src/browser.ts";
const { TalonBrowserIndex } = (await import(browserModulePath)) as {
  TalonBrowserIndex: BrowserIndexStatic;
};

/** Smallest valid WebAssembly binary (magic + version 1). */
const EMPTY_WASM = new Uint8Array([0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00]);

function packNumericIds(ids: number[]): ArrayBuffer {
  const rawJson = JSON.stringify({ total_hits: ids.length });
  const padded = rawJson + " ".repeat((8 - (rawJson.length % 8)) % 8);
  const jsonBytes = new TextEncoder().encode(padded);
  const buf = new ArrayBuffer(8 + jsonBytes.length + ids.length * 8);
  const view = new DataView(buf);
  view.setUint32(0, jsonBytes.length, true);
  new Uint8Array(buf, 8, jsonBytes.length).set(jsonBytes);
  for (let i = 0; i < ids.length; i++) {
    view.setBigUint64(8 + jsonBytes.length + i * 8, BigInt(ids[i]!), true);
  }
  return buf;
}

interface PostedMessage {
  data: Asked;
}

class FakeWorker {
  static instances: FakeWorker[] = [];
  readonly url: string | URL;
  readonly options: WorkerOptions | undefined;
  readonly posted: PostedMessage[] = [];
  terminated = false;
  onmessage: ((event: MessageEvent<Told>) => void) | null = null;
  onerror: ((event: ErrorEvent) => void) | null = null;
  autoReply = true;

  constructor(url: string | URL, options?: WorkerOptions) {
    this.url = url;
    this.options = options;
    FakeWorker.instances.push(this);
  }

  postMessage(data: Asked): void {
    this.posted.push({ data });
    if (!this.autoReply) {
      return;
    }
    const reply = defaultReply(data);
    if (reply) {
      queueMicrotask(() => {
        if (!this.terminated) {
          this.onmessage?.({ data: reply } as MessageEvent<Told>);
        }
      });
    }
  }

  deliver(told: Told): void {
    this.onmessage?.({ data: told } as MessageEvent<Told>);
  }

  terminate(): void {
    this.terminated = true;
  }
}

function defaultReply(asked: Asked): Told | undefined {
  switch (asked.op) {
    case "open":
      return { id: asked.id, ok: true, value: undefined };
    case "memory":
      return { id: asked.id, ok: true, value: 65_536 };
    case "read": {
      const cmd = JSON.parse(asked.command) as { op: string };
      if (cmd.op === "stats") {
        return {
          id: asked.id,
          ok: true,
          value: JSON.stringify({ ok: true, schema: { fields: {} }, documents: 1 }),
        };
      }
      if (cmd.op === "complete") {
        return {
          id: asked.id,
          ok: true,
          value: JSON.stringify({ ok: true, completions: ["enamel"] }),
        };
      }
      return {
        id: asked.id,
        ok: true,
        value: JSON.stringify({
          ok: true,
          search: { hits: [{ id: 1, score: 1.5 }], total_hits: 1 },
        }),
      };
    }
    case "ids":
      return { id: asked.id, ok: true, value: packNumericIds([1]) };
    case "write":
    case "update":
    case "sync_docs":
    case "sync":
    case "sync_end":
    case "persist":
      return undefined;
  }
}

const originalWorker = globalThis.Worker;
const originalWasmInstance = WebAssembly.Instance;
const originalFetch = globalThis.fetch;

afterEach(() => {
  FakeWorker.instances = [];
  globalThis.Worker = originalWorker;
  WebAssembly.Instance = originalWasmInstance;
  globalThis.fetch = originalFetch;
});

function installFakeWorker(): void {
  globalThis.Worker = FakeWorker as unknown as typeof Worker;
}

describe("browser open option validation", () => {
  test("refuses unknown options, bad option types, and openOrCreate with worker: false", async () => {
    await expect(TalonBrowserIndex.openOrCreate("docs", { worker: false })).rejects.toThrow(
      /openOrCreate: `worker: false` is not supported.*createEmpty\(\{ worker: false \}\)/,
    );
    await expect(TalonBrowserIndex.openOrCreate("docs", { fields: {} } as object)).rejects.toThrow(
      "write it as { schema: { fields: ... } }",
    );
    await expect(TalonBrowserIndex.createEmpty({ wasm_url: "/a.wasm" } as object)).rejects.toThrow(
      "did you mean `wasmUrl`?",
    );
    await expect(
      TalonBrowserIndex.createEmpty({ worker: "no" as unknown as boolean }),
    ).rejects.toThrow("createEmpty: `worker` must be a boolean");
    await expect(
      TalonBrowserIndex.createEmpty({ cjk: "ja" as unknown as boolean }),
    ).rejects.toThrow("createEmpty: `cjk` must be a boolean");
    await expect(
      TalonBrowserIndex.openBundle("/a.tsb", { cjk: "ja" as unknown as boolean }),
    ).rejects.toThrow("openBundle: `cjk` must be a boolean");
    await expect(TalonBrowserIndex.createEmpty({ wasmUrl: "" })).rejects.toThrow(
      "createEmpty: `wasmUrl` must be a non-empty string or URL",
    );
    await expect(
      TalonBrowserIndex.createEmpty({ wasmUrl: 42 as unknown as string }),
    ).rejects.toThrow("createEmpty: `wasmUrl` must be a non-empty string or URL");
    await expect(TalonBrowserIndex.createEmpty({ workerUrl: "   " })).rejects.toThrow(
      "createEmpty: `workerUrl` must be a non-empty string or URL",
    );
    await expect(TalonBrowserIndex.createEmpty({ wasmModule: {} })).rejects.toThrow(
      "createEmpty: `wasmModule` must be a WebAssembly.Module",
    );
  });
});

describe("worker loader options (wasmUrl, workerUrl, wasmModule)", () => {
  test("forwards custom workerUrl, string/URL wasmUrl, and pre-compiled wasmModule", async () => {
    installFakeWorker();
    const mod = new WebAssembly.Module(EMPTY_WASM);

    const a = await TalonBrowserIndex.openOrCreate("catalog", {
      workerUrl: "/assets/worker-abc123.js",
      wasmUrl: new URL("https://cdn.example.com/talonsearch-en.9c3d4e.wasm"),
    });
    const workerA = FakeWorker.instances[0]!;
    expect(workerA.url).toBe("/assets/worker-abc123.js");
    expect(workerA.options).toEqual({ type: "module" });
    const openA = workerA.posted[0]!.data;
    expect(openA.op).toBe("open");
    if (openA.op === "open") {
      expect(openA.name).toBe("catalog");
      // Resolved to an href string (URL objects cannot be structured-cloned via postMessage).
      expect(typeof openA.wasmUrl).toBe("string");
      expect(openA.wasmUrl).toBe("https://cdn.example.com/talonsearch-en.9c3d4e.wasm");
      expect(openA.wasmModule).toBeUndefined();
    }
    a.close();

    const workerUrlObj = new URL("https://cdn.example.com/browser-worker.js");
    const b = await TalonBrowserIndex.createEmpty({
      workerUrl: workerUrlObj,
      wasmModule: mod,
    });
    const workerB = FakeWorker.instances[1]!;
    expect(workerB.url).toBe(workerUrlObj);
    const openB = workerB.posted[0]!.data;
    expect(openB.op).toBe("open");
    if (openB.op === "open") {
      expect(openB.name).toBeUndefined();
      expect(openB.wasmModule).toBe(mod);
    }
    b.close();

    // Default workerUrl uses the static ./browser/browser-worker.js URL.
    const c = await TalonBrowserIndex.createEmpty();
    const workerC = FakeWorker.instances[2]!;
    expect(workerC.url).toBeInstanceOf(URL);
    expect(String(workerC.url)).toMatch(/\/browser\/browser-worker\.js$/);
    c.close();
  });

  test("wraps synchronous new Worker() throws as engine_stopped with cause", async () => {
    const syntaxErr = new DOMException("Failed to construct 'Worker': invalid URL", "SyntaxError");
    globalThis.Worker = function ThrowingWorker(url: string | URL) {
      if (String(url) === "https://[") {
        throw syntaxErr;
      }
      throw new Error("unexpected url");
    } as unknown as typeof Worker;

    let caught: unknown;
    try {
      await TalonBrowserIndex.createEmpty({ workerUrl: "https://[" });
    } catch (e) {
      caught = e;
    }
    expect(caught).toBeInstanceOf(Error);
    expect(caught).toMatchObject({
      code: "engine_stopped",
      cause: syntaxErr,
    });
    expect((caught as Error).message).toContain("the search worker did not start:");

    await expect(
      TalonBrowserIndex.openOrCreate("docs", { workerUrl: "https://[" }),
    ).rejects.toMatchObject({
      code: "engine_stopped",
      cause: syntaxErr,
    });
  });

  test("resolves relative wasmUrl against document.baseURI before location.href in worker and direct modes", async () => {
    installFakeWorker();
    const g = globalThis as Record<string, unknown>;
    const hadDocument = Object.hasOwn(g, "document");
    const prevDocument = g["document"];
    const hadLocation = Object.hasOwn(g, "location");
    const prevLocation = g["location"];
    try {
      g["document"] = { baseURI: "https://cdn.example.com/static/app/" };
      g["location"] = { href: "https://app.example.com/docs/page.html" };

      const w = await TalonBrowserIndex.createEmpty({ wasmUrl: "./talonsearch-en.abc.wasm" });
      const openW = FakeWorker.instances[0]!.posted[0]!.data;
      expect(openW.op).toBe("open");
      if (openW.op === "open") {
        expect(openW.wasmUrl).toBe("https://cdn.example.com/static/app/talonsearch-en.abc.wasm");
      }
      w.close();

      // Direct mode resolves relative wasmUrl against document.baseURI too.
      const fetched: string[] = [];
      globalThis.fetch = ((input: string | URL | Request) => {
        fetched.push(String(input));
        return Promise.resolve(
          new Response(EMPTY_WASM, { headers: { "content-type": "application/wasm" } }),
        );
      }) as typeof fetch;
      await expect(
        TalonBrowserIndex.createEmpty({ worker: false, wasmUrl: "./talonsearch-en.abc.wasm" }),
      ).rejects.toMatchObject({ code: "engine_stopped" });
      expect(fetched[0]).toBe("https://cdn.example.com/static/app/talonsearch-en.abc.wasm");

      // Falls back to location.href when document is absent.
      delete g["document"];
      const w2 = await TalonBrowserIndex.createEmpty({ wasmUrl: "./talonsearch-en.def.wasm" });
      const openW2 = FakeWorker.instances[1]!.posted[0]!.data;
      expect(openW2.op).toBe("open");
      if (openW2.op === "open") {
        expect(openW2.wasmUrl).toBe("https://app.example.com/docs/talonsearch-en.def.wasm");
      }
      w2.close();
    } finally {
      if (hadDocument) {
        g["document"] = prevDocument;
      } else {
        delete g["document"];
      }
      if (hadLocation) {
        g["location"] = prevLocation;
      } else {
        delete g["location"];
      }
    }
  });
});

describe("AbortSignal on TalonBrowserIndex queries", () => {
  test("strips signal in searchBody without mutating input", () => {
    const controller = new AbortController();
    const input = { q: "mug", limit: 5, signal: controller.signal };
    const body = searchBody(input);
    expect(body).toEqual({ q: "mug", limit: 5 });
    expect("signal" in body).toBe(false);
    expect(input.signal).toBe(controller.signal);

    const filter: Record<string, unknown> = { shop: 7, brand: undefined };
    const withFilter = searchBody({
      q: "mug",
      filter,
      signal: controller.signal,
    });
    expect(withFilter).toEqual({ q: "mug", filter: { shop: 7 }, unset_filters: ["brand"] });
    expect("signal" in withFilter).toBe(false);
  });

  test("rejects immediately when signal is already aborted and sends nothing to the worker", async () => {
    installFakeWorker();
    const index = await TalonBrowserIndex.createEmpty();
    const worker = FakeWorker.instances[0]!;
    const beforeCount = worker.posted.length;

    const customErr = new Error("custom abort reason");
    const abortedCustom = new AbortController();
    abortedCustom.abort(customErr);

    await expect(index.search("mug", { signal: abortedCustom.signal })).rejects.toBe(customErr);
    await expect(
      index.searchStructured({ query: { kind: "match_all" }, signal: abortedCustom.signal }),
    ).rejects.toBe(customErr);
    await expect(
      index.msearch([{ q: "mug" }, { q: "cup" }], { signal: abortedCustom.signal }),
    ).rejects.toBe(customErr);
    await expect(
      index.msearch([{ q: "mug" }, { q: "cup", signal: abortedCustom.signal }]),
    ).rejects.toBe(customErr);
    await expect(index.searchIds("mug", { signal: abortedCustom.signal })).rejects.toBe(customErr);
    await expect(index.complete("mu", { signal: abortedCustom.signal })).rejects.toBe(customErr);
    expect(worker.posted.length).toBe(beforeCount);

    // Fallback DOMException("Aborted", "AbortError") when signal.reason is undefined.
    const syntheticAborted = {
      aborted: true,
      reason: undefined,
      addEventListener() {},
      removeEventListener() {},
    } as unknown as AbortSignal;
    let caught: unknown;
    try {
      await index.search("mug", { signal: syntheticAborted });
    } catch (e) {
      caught = e;
    }
    expect(caught).toBeInstanceOf(DOMException);
    expect((caught as DOMException).name).toBe("AbortError");
    expect((caught as DOMException).message).toBe("Aborted");
    expect(worker.posted.length).toBe(beforeCount);
    index.close();
  });

  function spySignal(signal: AbortSignal): { added: () => number; removed: () => number } {
    let addCount = 0;
    let removeCount = 0;
    const origAdd = signal.addEventListener.bind(signal);
    const origRemove = signal.removeEventListener.bind(signal);
    signal.addEventListener = (...args: Parameters<AbortSignal["addEventListener"]>) => {
      addCount++;
      return origAdd(...args);
    };
    signal.removeEventListener = (...args: Parameters<AbortSignal["removeEventListener"]>) => {
      removeCount++;
      return origRemove(...args);
    };
    return { added: () => addCount, removed: () => removeCount };
  }

  test("aborts in-flight worker requests immediately, cleans up listeners, and keeps the worker alive", async () => {
    installFakeWorker();
    const index = await TalonBrowserIndex.createEmpty();
    const worker = FakeWorker.instances[0]!;
    worker.autoReply = false;

    const ac = new AbortController();
    const spy1 = spySignal(ac.signal);

    // 1. In-flight abort rejects immediately without terminating the worker.
    const inFlight = index.search("mug", { signal: ac.signal });
    const postedSearch = worker.posted.at(-1)!.data;
    expect(postedSearch.op).toBe("read");
    if (postedSearch.op === "read") {
      expect(JSON.parse(postedSearch.command)).toEqual({ op: "search", q: "mug" });
    }
    const reason = new DOMException("superseded", "AbortError");
    ac.abort(reason);
    await expect(inFlight).rejects.toBe(reason);
    expect(worker.terminated).toBe(false);
    expect(spy1.added()).toBe(1);
    expect(spy1.removed()).toBe(1);

    // Late reply for the aborted request ID is ignored safely.
    worker.deliver({
      id: postedSearch.id,
      ok: true,
      value: JSON.stringify({ ok: true, search: { hits: [], total_hits: 0 } }),
    });

    // 2. Subsequent queries succeed and remove their listeners on settlement.
    const ac2 = new AbortController();
    const spy2 = spySignal(ac2.signal);

    worker.autoReply = true;
    const res = await index.search("mug", { signal: ac2.signal });
    expect(res.total_hits).toBe(1);
    expect(spy2.added()).toBe(1);
    expect(spy2.removed()).toBe(1);

    // 3. msearch rejects invalid options and strips signal on both shared and per-item signals.
    await expect(index.msearch([{ q: "mug" }], { bad: true } as object)).rejects.toThrow(
      "msearch: unknown option `bad`",
    );
    await expect(
      index.msearch([{ q: "mug" }], { signal: 123 as unknown as AbortSignal }),
    ).rejects.toThrow("msearch: `signal` must be an AbortSignal");

    worker.autoReply = false;
    const mAc = new AbortController();
    const mPending = index.msearch([{ q: "a" }, { q: "b" }], { signal: mAc.signal });
    mAc.abort(new Error("batch cancelled"));
    await expect(mPending).rejects.toThrow("batch cancelled");
    expect(worker.terminated).toBe(false);

    // 4. Closing an index with an in-flight signal cleans up its listener.
    const closeAc = new AbortController();
    const closeSpy = spySignal(closeAc.signal);
    const dangling = index.complete("en", { signal: closeAc.signal });
    index.close();
    await expect(dangling).rejects.toThrow("this TalonBrowserIndex is closed");
    expect(closeSpy.removed()).toBe(1);
  });
});

describe("main-thread mode (worker: false) with DirectBackend", () => {
  function installFakeWasmEngine(opts?: {
    openAnswer?: { ok: boolean; code?: string; error?: string };
    extraSlots?: number;
    trapChanges?: boolean;
    failSecondInstance?: boolean;
  }): { commands: string[]; instances: () => number } {
    const encoder = new TextEncoder();
    const decoder = new TextDecoder();
    const commands: string[] = [];
    let instanceCount = 0;

    class FakeInstance {
      readonly exports: Record<string, unknown>;
      constructor() {
        const myIndex = ++instanceCount;
        if (opts?.failSecondInstance && myIndex >= 2) {
          throw new WebAssembly.RuntimeError("out of memory");
        }
        const memory = new WebAssembly.Memory({ initial: 2 });
        let inputLen = 0;
        let answerLen = 0;
        const docs = new Map<number, Record<string, unknown>>();
        const syncDocs: Record<string, unknown>[] = [];
        const writeAnswer = (bytes: Uint8Array): number => {
          const offset = 32_768;
          new Uint8Array(memory.buffer).set(bytes, offset);
          answerLen = bytes.length;
          return offset;
        };
        const readInput = (): string => decoder.decode(new Uint8Array(memory.buffer, 0, inputLen));
        this.exports = {
          memory,
          room(bytes: number): number {
            inputLen = bytes;
            return 0;
          },
          open(): number {
            return writeAnswer(encoder.encode(JSON.stringify(opts?.openAnswer ?? { ok: true })));
          },
          run(): number {
            const text = readInput();
            commands.push(text);
            const cmd = JSON.parse(text) as Record<string, unknown>;
            switch (cmd["op"]) {
              case "stats":
                return writeAnswer(
                  encoder.encode(
                    JSON.stringify({ ok: true, schema: { fields: {} }, documents: docs.size }),
                  ),
                );
              case "upsert": {
                const list = cmd["docs"] as Record<string, unknown>[];
                for (const d of list) {
                  docs.set(d["id"] as number, d);
                }
                return writeAnswer(
                  encoder.encode(JSON.stringify({ ok: true, count: list.length })),
                );
              }
              case "search": {
                const q = String(cmd["q"] ?? "").toLowerCase();
                const hits = [...docs.values()]
                  .filter(
                    (d) =>
                      !q ||
                      String(d["title"] ?? "")
                        .toLowerCase()
                        .includes(q),
                  )
                  .map((d) => ({ id: d["id"] as number, score: 1 }));
                return writeAnswer(
                  encoder.encode(
                    JSON.stringify({ ok: true, search: { hits, total_hits: hits.length } }),
                  ),
                );
              }
              case "complete":
                return writeAnswer(
                  encoder.encode(JSON.stringify({ ok: true, completions: ["mug"] })),
                );
              case "sync_begin":
                syncDocs.length = 0;
                return writeAnswer(encoder.encode(JSON.stringify({ ok: true, sync_id: "s1" })));
              case "sync_put":
                syncDocs.push(...(cmd["docs"] as Record<string, unknown>[]));
                return writeAnswer(encoder.encode(JSON.stringify({ ok: true })));
              case "sync_commit": {
                const deleted = docs.size;
                docs.clear();
                for (const d of syncDocs) {
                  docs.set(d["id"] as number, d);
                }
                return writeAnswer(
                  encoder.encode(
                    JSON.stringify({
                      ok: true,
                      sync: { written: syncDocs.length, unchanged: 0, deleted },
                    }),
                  ),
                );
              }
              default:
                return writeAnswer(encoder.encode(JSON.stringify({ ok: true })));
            }
          },
          search_ids(): number {
            commands.push(`ids:${readInput()}`);
            return writeAnswer(new Uint8Array(packNumericIds([...docs.keys()])));
          },
          answer_bytes: () => answerLen,
          documents: () => docs.size,
          slots: () => docs.size + (opts?.extraSlots ?? 0),
          note() {},
          clear_changes() {},
          changes: () => {
            if (opts?.trapChanges) {
              throw new WebAssembly.RuntimeError("unreachable");
            }
            return writeAnswer(new Uint8Array());
          },
        };
      }
    }

    WebAssembly.Instance = FakeInstance as unknown as typeof WebAssembly.Instance;
    return { commands, instances: () => instanceCount };
  }

  test("runs createEmpty({ worker: false }) via wasmModule and wasmUrl without creating a Worker", async () => {
    installFakeWorker();
    const { commands } = installFakeWasmEngine();
    const mod = new WebAssembly.Module(EMPTY_WASM);

    const index = await TalonBrowserIndex.createEmpty({ worker: false, wasmModule: mod });
    expect(FakeWorker.instances).toHaveLength(0);

    await index.upsert({ id: 1, title: "Enamel mug" });
    const search = await index.search("mug", { signal: new AbortController().signal });
    expect(search.hits.map((h) => h.id)).toEqual([1]);
    expect([...(await index.searchIds("mug")).ids]).toEqual([1]);
    expect(await index.complete("mu")).toEqual(["mug"]);
    expect(await index.sync([{ id: 2, title: "Steel mug" }])).toEqual({
      written: 1,
      unchanged: 0,
      deleted: 1,
    });
    expect((await index.stats()).documents).toBe(1);
    await expect(index.persist()).rejects.toThrow("this index is only in memory");

    // Pre-aborted signal rejects before hitting the engine.
    const countBefore = commands.length;
    const ac = new AbortController();
    ac.abort(new Error("main-thread abort"));
    await expect(index.search("mug", { signal: ac.signal })).rejects.toThrow("main-thread abort");
    expect(commands.length).toBe(countBefore);

    // Stripped signal never reaches engine JSON.
    for (const cmd of commands) {
      expect(cmd).not.toContain('"signal"');
    }

    index.close();
    await expect(index.search("mug")).rejects.toThrow("this TalonBrowserIndex is closed");

    // Also verify wasmUrl fetches over HTTP in main-thread mode.
    let requested = 0;
    const server = Bun.serve({
      port: 0,
      hostname: "127.0.0.1",
      fetch() {
        requested++;
        return new Response(EMPTY_WASM, { headers: { "content-type": "application/wasm" } });
      },
    });
    try {
      const fromUrl = await TalonBrowserIndex.createEmpty({
        worker: false,
        wasmUrl: `http://127.0.0.1:${server.port}/talonsearch-en.abc123.wasm`,
      });
      expect(requested).toBeGreaterThan(0);
      expect(FakeWorker.instances).toHaveLength(0);
      fromUrl.close();
    } finally {
      await server.stop(true);
    }
  });

  test("preserves engine_stopped on invalid WASM module and invalid_request on bad schema in direct and worker modes", async () => {
    const emptyMod = new WebAssembly.Module(EMPTY_WASM);

    // 1. Direct mode: EMPTY_WASM lacks exports -> code: "engine_stopped".
    await expect(
      TalonBrowserIndex.createEmpty({ worker: false, wasmModule: emptyMod }),
    ).rejects.toMatchObject({ code: "engine_stopped" });

    // 2. Worker mode (real browser-worker.ts): EMPTY_WASM -> code: "engine_stopped".
    const g = globalThis as Record<string, unknown>;
    const hadPostMessage = Object.hasOwn(g, "postMessage");
    const prevPostMessage = g["postMessage"];
    try {
      const workerOnMessage = await getWorkerOnMessage();
      const sendToWorker = (asked: Asked): Promise<Told> =>
        new Promise((resolve) => {
          g["postMessage"] = (told: Told) => resolve(told);
          workerOnMessage({ data: asked });
        });

      const badWasmReply = await sendToWorker({
        id: 1,
        op: "open",
        name: undefined,
        schema: undefined,
        wasmModule: emptyMod,
      });
      expect(badWasmReply).toMatchObject({ id: 1, ok: false, code: "engine_stopped" });

      // 3. Invalid schema preserves engine-reported code: "invalid_request" in both modes.
      installFakeWasmEngine({
        openAnswer: { ok: false, code: "invalid_request", error: "unknown field type `titel`" },
      });
      await expect(
        TalonBrowserIndex.createEmpty({ worker: false, wasmModule: emptyMod }),
      ).rejects.toMatchObject({
        code: "invalid_request",
        message: "unknown field type `titel`",
      });
      const badSchemaReply = await sendToWorker({
        id: 2,
        op: "open",
        name: undefined,
        schema: '{"fields":{"a":"titel"}}',
        wasmModule: emptyMod,
      });
      expect(badSchemaReply).toEqual({
        id: 2,
        ok: false,
        code: "invalid_request",
        error: "unknown field type `titel`",
      });
    } finally {
      if (hadPostMessage) {
        g["postMessage"] = prevPostMessage;
      } else {
        delete g["postMessage"];
      }
    }
  });

  test("propagates engine_stopped when source engine traps during DirectBackend rebuild, and backs off if only replacement fails", async () => {
    const mod = new WebAssembly.Module(EMPTY_WASM);

    // Source engine traps inside changes() during threshold-triggered #tidy() rebuild.
    installFakeWasmEngine({ extraSlots: 1500, trapChanges: true });
    const trapping = await TalonBrowserIndex.createEmpty({ worker: false, wasmModule: mod });
    await expect(trapping.upsert({ id: 1, title: "Enamel mug" })).rejects.toMatchObject({
      code: "engine_stopped",
    });
    await expect(trapping.search("mug")).rejects.toMatchObject({ code: "engine_stopped" });
    await expect(trapping.stats()).rejects.toMatchObject({ code: "engine_stopped" });

    // Replacement engine fails (e.g. OOM) while source engine stays usable -> backs off, write & reads succeed.
    const { instances } = installFakeWasmEngine({ extraSlots: 1500, failSecondInstance: true });
    const resilient = await TalonBrowserIndex.createEmpty({ worker: false, wasmModule: mod });
    expect(await resilient.upsert({ id: 1, title: "Steel mug" })).toBe(1);
    expect(instances()).toBe(2);
    expect((await resilient.search("steel")).hits.map((h) => h.id)).toEqual([1]);
    // Backoff prevents immediately retrying the failed rebuild on the next write.
    expect(await resilient.upsert({ id: 2, title: "Camp mug" })).toBe(1);
    expect(instances()).toBe(2);
    resilient.close();
  });

  test("runs multi-batch sync cleanly in worker mode", async () => {
    const mod = new WebAssembly.Module(EMPTY_WASM);
    const { commands } = installFakeWasmEngine();

    // Multi-batch sync in worker mode (real browser-worker.ts).
    const g = globalThis as Record<string, unknown>;
    const hadPostMessage = Object.hasOwn(g, "postMessage");
    const prevPostMessage = g["postMessage"];
    try {
      const workerOnMessage = await getWorkerOnMessage();
      const sendToWorker = (asked: Asked): Promise<Told> =>
        new Promise((resolve) => {
          g["postMessage"] = (told: Told) => resolve(told);
          workerOnMessage({ data: asked });
        });

      expect(
        await sendToWorker({
          id: 10,
          op: "open",
          name: undefined,
          schema: undefined,
          wasmModule: mod,
        }),
      ).toEqual({ id: 10, ok: true, value: undefined });

      // Send two batches to sync 1 and commit.
      expect(
        await sendToWorker({
          id: 11,
          op: "sync_docs",
          sync: 1,
          docs: '[{"id":1,"title":"Batch one"}]',
        }),
      ).toEqual({ id: 11, ok: true, value: undefined });
      expect(
        await sendToWorker({
          id: 12,
          op: "sync_docs",
          sync: 1,
          docs: '[{"id":2,"title":"Batch two"}]',
        }),
      ).toEqual({ id: 12, ok: true, value: undefined });
      const syncReply = await sendToWorker({
        id: 13,
        op: "sync",
        sync: 1,
        filter: "{}",
        allowEmpty: false,
      });
      expect(syncReply.ok).toBe(true);
      if (syncReply.ok) {
        expect(JSON.parse(syncReply.value as string)).toEqual({
          ok: true,
          sync: { written: 2, unchanged: 0, deleted: 0 },
        });
      }
      const putCommands = commands.filter((c) => c.includes('"sync_put"'));
      expect(putCommands).toHaveLength(2);
      expect(putCommands[0]).toContain("Batch one");
      expect(putCommands[1]).toContain("Batch two");
    } finally {
      if (hadPostMessage) {
        g["postMessage"] = prevPostMessage;
      } else {
        delete g["postMessage"];
      }
    }
  });
});

let cachedWorkerOnMessage: ((ev: { data: Asked }) => void) | undefined;
async function getWorkerOnMessage(): Promise<(ev: { data: Asked }) => void> {
  if (cachedWorkerOnMessage) {
    return cachedWorkerOnMessage;
  }
  const g = globalThis as Record<string, unknown>;
  const hadOnMessage = Object.hasOwn(g, "onmessage");
  const prevOnMessage = g["onmessage"];
  try {
    const workerModulePath = "../src/browser/browser-worker.ts";
    await import(workerModulePath);
    cachedWorkerOnMessage = g["onmessage"] as (ev: { data: Asked }) => void;
    return cachedWorkerOnMessage;
  } finally {
    if (hadOnMessage) {
      g["onmessage"] = prevOnMessage;
    } else {
      delete g["onmessage"];
    }
  }
}

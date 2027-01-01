/**
 * Search in the browser itself, without a server. By default the index runs in a web worker, and its
 * documents can be kept in the browser's storage for the next visit.
 */
import {
  assertDocId,
  fieldWith,
  searchBody,
  sendBatches,
  snapshotOptions,
  syncFilter,
} from "./batch.ts";
import type { Asked, Question, Told } from "./browser/browser-worker.ts";
import { databaseName, done } from "./browser/kept-docs.ts";
import {
  EngineStopped,
  needsAllStemmers,
  resolveWasmModule,
  startEngine,
  WasmEngine,
} from "./browser/wasm-engine.ts";
import { readIds } from "./ids.ts";
import {
  checkCompleteOptions,
  checkIdsOptions,
  checkIndexOptions,
  checkMsearchOptions,
  checkRequest,
  checkSearchOptions,
} from "./options.ts";
import type {
  AnyDoc,
  BrowserStatsResponse,
  CompleteOptions,
  DocId,
  DocInput,
  DocOf,
  FieldList,
  IdOf,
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
  UpdateReport,
} from "./types.ts";

// A consumer that emits declarations can only name types this entry point exports.
export type { BrowserStatsResponse, DocInput } from "./types.ts";

/** Options for opening a `TalonBrowserIndex`. */
export interface BrowserOpenOptions {
  /** The settings of the index. */
  schema?: IndexSchema;
  /** Custom URL for the `.wasm` module instead of the bundled asset. */
  wasmUrl?: string | URL;
  /** Custom URL for `browser-worker.js` when running in a web worker. */
  workerUrl?: string | URL;
  /** Pre-compiled `WebAssembly.Module` to instantiate instead of fetching a `.wasm` file. Takes precedence over `wasmUrl`. */
  wasmModule?: WebAssembly.Module;
  /** Run the index in a web worker (`true`, default) or directly on the main thread (`false`, `createEmpty` only). */
  worker?: boolean;
  /**
   * Search inside Chinese, Japanese and Korean text, with a larger engine. Without it, each run of such
   * characters is one word. An index in another language than English or `"none"` always does.
   */
  cjk?: boolean;
}

const OPEN_OPTIONS = ["schema", "wasmUrl", "workerUrl", "wasmModule", "worker", "cjk"];
const FEW = 1000;
const encoder = new TextEncoder();

interface Waiting {
  resolve: (value: unknown) => void;
  reject: (error: Error) => void;
}

interface IndexBackend {
  ask<T>(question: Question, signals?: readonly (AbortSignal | null | undefined)[]): Promise<T>;
  close(why: Error): void;
}

function abortReason(signal: AbortSignal): Error {
  return (signal.reason ?? new DOMException("Aborted", "AbortError")) as Error;
}

function watchSignals(
  signals: readonly (AbortSignal | null | undefined)[],
  onAbort: (reason: Error) => void,
): { aborted: true; reason: Error } | { aborted: false; cleanup: () => void } {
  const active: AbortSignal[] = [];
  for (const s of signals) {
    if (!s) {
      continue;
    }
    if (s.aborted) {
      return { aborted: true, reason: abortReason(s) };
    }
    if (!active.includes(s)) {
      active.push(s);
    }
  }
  if (active.length === 0) {
    return { aborted: false, cleanup: () => {} };
  }
  let finished = false;
  const handlers: [AbortSignal, () => void][] = [];
  const cleanup = (): void => {
    if (finished) {
      return;
    }
    finished = true;
    for (const [s, fn] of handlers) {
      s.removeEventListener("abort", fn);
    }
  };
  for (const s of active) {
    const fn = (): void => {
      cleanup();
      onAbort(abortReason(s));
    };
    handlers.push([s, fn]);
    s.addEventListener("abort", fn, { once: true });
  }
  return { aborted: false, cleanup };
}

function resolveUrl(url: string | URL): string {
  if (url instanceof URL) {
    return url.href;
  }
  const g = globalThis as { document?: { baseURI?: unknown }; location?: { href?: unknown } };
  const docBase = g.document?.baseURI;
  const locHref = g.location?.href;
  const baseHref =
    typeof docBase === "string" && docBase.length > 0
      ? docBase
      : typeof locHref === "string" && locHref.length > 0
        ? locHref
        : undefined;
  try {
    return baseHref ? new URL(url, baseHref).href : new URL(url).href;
  } catch {
    return url;
  }
}

function checkUrlOption(call: string, name: string, value: unknown): void {
  if (value === undefined) {
    return;
  }
  if (typeof value === "string") {
    if (value.trim() === "") {
      throw new TypeError(`${call}: \`${name}\` must be a non-empty string or URL`);
    }
    return;
  }
  if (!(value instanceof URL)) {
    throw new TypeError(`${call}: \`${name}\` must be a non-empty string or URL`);
  }
}

function checkBoolean(call: string, option: string, value: unknown): void {
  if (value !== undefined && typeof value !== "boolean") {
    throw new TypeError(`${call}: \`${option}\` must be a boolean`);
  }
}

function checkBrowserOpenOptions(
  call: "openOrCreate" | "createEmpty",
  opts: BrowserOpenOptions | undefined,
): void {
  checkIndexOptions(call, opts, OPEN_OPTIONS);
  if (!opts) {
    return;
  }
  for (const option of ["worker", "cjk"] as const) {
    checkBoolean(call, option, opts[option]);
  }
  if (call === "openOrCreate" && opts.worker === false) {
    throw new TypeError(
      "openOrCreate: `worker: false` is not supported because IndexedDB persistence runs in a web worker; use createEmpty({ worker: false }) for an in-memory index on the main thread",
    );
  }
  checkUrlOption(call, "wasmUrl", opts.wasmUrl);
  checkUrlOption(call, "workerUrl", opts.workerUrl);
  if (opts.wasmModule !== undefined && !(opts.wasmModule instanceof WebAssembly.Module)) {
    throw new TypeError(`${call}: \`wasmModule\` must be a WebAssembly.Module`);
  }
}

/** The worker of one index, which answers each question by its number. */
class IndexWorker implements IndexBackend {
  readonly #worker: Worker;
  readonly #waiting = new Map<number, Waiting>();
  #asked = 0;
  #closed: Error | undefined;

  constructor(workerUrl?: string | URL) {
    try {
      this.#worker =
        workerUrl !== undefined
          ? new Worker(workerUrl, { type: "module" })
          : new Worker(new URL("./browser/browser-worker.js", import.meta.url), {
              type: "module",
            });
    } catch (e) {
      const why = e instanceof Error ? e.message : String(e);
      throw withCode(
        new Error(`the search worker did not start: ${why}`, { cause: e }),
        "engine_stopped",
      );
    }
    this.#worker.onmessage = ({ data }: MessageEvent<Told>) => {
      const waiting = this.#waiting.get(data.id);
      if (!waiting) {
        return;
      }
      if (data.ok) {
        waiting.resolve(data.value);
      } else {
        waiting.reject(withCode(new Error(data.error), data.code));
      }
    };
    // Nothing in the worker throws outside an answer, so it did not start.
    const target = workerUrl ? String(workerUrl) : "browser/browser-worker.js";
    this.#worker.onerror = (event) => {
      const why = event.message || `is ${target} installed?`;
      this.close(withCode(new Error(`the search worker did not start: ${why}`), "engine_stopped"));
    };
  }

  ask<T>(
    question: Question,
    signals: readonly (AbortSignal | null | undefined)[] = [],
    transfer?: Transferable[],
  ): Promise<T> {
    for (const s of signals) {
      if (s?.aborted) {
        return Promise.reject(abortReason(s));
      }
    }
    if (this.#closed) {
      return Promise.reject(this.#closed);
    }
    const asked: Asked = { ...question, id: this.#asked++ };
    return new Promise<T>((resolve, reject) => {
      let cleanup = (): void => {};
      const settle = (fn: () => void): void => {
        this.#waiting.delete(asked.id);
        cleanup();
        fn();
      };
      const watched = watchSignals(signals, (reason) => {
        settle(() => reject(reason));
      });
      if (watched.aborted) {
        reject(watched.reason);
        return;
      }
      cleanup = watched.cleanup;
      this.#waiting.set(asked.id, {
        resolve: (value) => settle(() => resolve(value as T)),
        reject: (error) => settle(() => reject(error)),
      });
      try {
        this.#worker.postMessage(asked, transfer ?? []);
      } catch (e) {
        settle(() => reject(e instanceof Error ? e : new Error(String(e), { cause: e })));
      }
    });
  }

  close(why: Error): void {
    this.#closed ??= why;
    this.#worker.terminate();
    const pending = [...this.#waiting.values()];
    this.#waiting.clear();
    for (const { reject } of pending) {
      reject(this.#closed);
    }
  }
}

/** Main-thread in-memory backend for `createEmpty({ worker: false })`. */
class DirectBackend implements IndexBackend {
  readonly #module: WebAssembly.Module;
  readonly #schema: string;
  #engine: WasmEngine | undefined;
  #closed: Error | undefined;
  #few = FEW;
  readonly #syncs = new Map<number, string[]>();

  private constructor(module: WebAssembly.Module, schema: string, engine: WasmEngine) {
    this.#module = module;
    this.#schema = schema;
    this.#engine = engine;
  }

  static async open(
    schema: string | undefined,
    wasmUrl: string | undefined,
    wasmModule: WebAssembly.Module | undefined,
    cjk: boolean,
  ): Promise<DirectBackend> {
    const customModule = wasmModule !== undefined || wasmUrl !== undefined;
    const full = customModule || cjk || needsAllStemmers(schema);
    const module = await resolveWasmModule({ full, wasmUrl, wasmModule }).catch((e: unknown) => {
      throw withCode(
        new Error(`the search engine did not start: ${String(e)}`, { cause: e }),
        "engine_stopped",
      );
    });
    const schemaText = schema ?? "";
    const engine = startEngine(module, schemaText, cjk);
    return new DirectBackend(module, schemaText, engine);
  }

  async ask<T>(
    question: Question,
    signals: readonly (AbortSignal | null | undefined)[] = [],
  ): Promise<T> {
    for (const s of signals) {
      if (s?.aborted) {
        throw abortReason(s);
      }
    }
    if (this.#closed) {
      throw this.#closed;
    }
    const engine = this.#engine;
    if (!engine) {
      throw withCode(
        new Error("the search engine stopped, and its index was only in memory"),
        "engine_stopped",
      );
    }
    try {
      switch (question.op) {
        case "open":
        case "open_bundle":
          return undefined as T;
        case "read":
          return engine.run(encoder.encode(question.command)) as T;
        case "ids":
          return engine.searchIds(encoder.encode(question.request)) as T;
        case "write":
        case "update": {
          const answer = engine.run(encoder.encode(question.command));
          this.#tidy();
          return answer as T;
        }
        case "sync_docs": {
          const batches = this.#syncs.get(question.sync);
          if (batches) {
            batches.push(question.docs);
          } else {
            this.#syncs.set(question.sync, [question.docs]);
          }
          return undefined as T;
        }
        case "sync": {
          const batches = this.#syncs.get(question.sync) ?? [];
          this.#syncs.delete(question.sync);
          const runChecked = (command: string): { answer: string; sync_id?: string } => {
            const answer = engine.run(encoder.encode(command));
            const parsed = JSON.parse(answer) as {
              ok: boolean;
              code?: string;
              error?: string;
              sync_id?: string;
            };
            if (!parsed.ok) {
              throw withCode(
                new Error(parsed.error ?? "the search engine gave no reason"),
                parsed.code ?? "error",
              );
            }
            return { answer, sync_id: parsed.sync_id };
          };
          const begun = runChecked(`{"op":"sync_begin","filter":${question.filter}}`);
          const id = JSON.stringify(begun.sync_id);
          try {
            for (let i = 0; i < batches.length; i++) {
              const docs = batches[i];
              batches[i] = "";
              runChecked(`{"op":"sync_put","sync_id":${id},"docs":${docs}}`);
            }
            batches.length = 0;
            const committed = runChecked(
              `{"op":"sync_commit","sync_id":${id},"allow_empty":${question.allowEmpty}}`,
            );
            this.#tidy();
            return committed.answer as T;
          } catch (e) {
            batches.length = 0;
            if (!(e instanceof EngineStopped)) {
              engine.run(encoder.encode(`{"op":"sync_abort","sync_id":${id}}`));
            }
            throw e;
          }
        }
        case "sync_end":
          this.#syncs.delete(question.sync);
          return undefined as T;
        case "persist":
          throw new Error("this index is only in memory; `openOrCreate` keeps one");
        case "memory":
          return engine.memoryBytes as T;
      }
    } catch (e) {
      if (e instanceof EngineStopped) {
        const stopped = withCode(
          new Error("the search engine stopped, and its index was only in memory", { cause: e }),
          "engine_stopped",
        );
        this.close(stopped);
        throw stopped;
      }
      throw e;
    }
  }

  #tidy(): void {
    const engine = this.#engine;
    if (!engine) {
      return;
    }
    const { documents, slots } = engine;
    const inVain = slots - documents;
    if (inVain <= Math.max(documents, this.#few)) {
      return;
    }
    try {
      const next = new WasmEngine(this.#module, this.#schema);
      for (const command of engine.allDocuments()) {
        const parsed = JSON.parse(next.run(command)) as {
          ok: boolean;
          code?: string;
          error?: string;
        };
        if (!parsed.ok) {
          throw withCode(
            new Error(parsed.error ?? "the search engine gave no reason"),
            parsed.code ?? "error",
          );
        }
      }
      this.#engine = next;
      this.#few = FEW;
    } catch (e) {
      if (engine.isStopped) {
        throw e;
      }
      this.#few = 2 * inVain;
    }
  }

  close(why: Error): void {
    this.#closed ??= why;
    this.#engine = undefined;
    this.#syncs.clear();
  }
}

function withCode(error: Error, code: string | undefined): Error {
  return Object.assign(error, { code });
}

export type BundleSource = string | URL | ArrayBuffer | ArrayBufferView;

export interface OpenBundleOptions {
  /** Aborts the network fetch when `source` is a URL string or `URL`. */
  signal?: AbortSignal;
  /**
   * Split searches such as `Rust検索` into their words, also when the bundle has no Chinese, Japanese or Korean
   * text, with a larger engine. A bundle that has some always does.
   */
  cjk?: boolean;
}

/**
 * One index in the browser, typed by your document, its ID and the list of its fields. It has the calls of
 * `TalonIndex`. Open it with `openOrCreate`, `createEmpty`, or `openBundle`.
 *
 * An error that is not about a wrong call has a `code`: `invalid_request`, `invalid_bundle`, `read_only`,
 * `storage_full`, `storage_unavailable`, `schema_changed`, `index_deleted` or `engine_stopped`.
 */
export class TalonBrowserIndex<
  D extends object = DocInput,
  Id extends DocId = number,
  L extends FieldList = FieldList,
> {
  readonly #worker: IndexBackend;
  /** The field that holds the ID of a document. */
  readonly #idField: string;
  readonly #readOnly: boolean;
  #syncs = 0;

  private constructor(worker: IndexBackend, idField: string, readOnly = false) {
    this.#worker = worker;
    this.#idField = idField;
    this.#readOnly = readOnly;
  }

  /**
   * Opens the index whose documents this browser keeps under `name`, or an empty one. All pages of the site
   * share them. Resolves once every kept document can be found. Without a `schema`, the one before counts;
   * with another one, the documents are indexed by it.
   */
  static openOrCreate<const L extends FieldList>(
    name: string,
    opts: Omit<BrowserOpenOptions, "schema"> & { schema: IndexSchema<L> & { fields: L } },
  ): Promise<TalonBrowserIndex<DocOf<L>, IdOf<L>, L>>;
  static openOrCreate<D extends object = DocInput, Id extends DocId = number>(
    name: string,
    opts?: BrowserOpenOptions,
  ): Promise<TalonBrowserIndex<D, Id>>;
  static async openOrCreate(
    name: string,
    opts?: BrowserOpenOptions,
  ): Promise<TalonBrowserIndex<AnyDoc, DocId>> {
    if (typeof name !== "string" || name === "") {
      throw new TypeError(
        "openOrCreate(name, { schema }) needs a name to keep the documents under",
      );
    }
    checkBrowserOpenOptions("openOrCreate", opts);
    return TalonBrowserIndex.#open(name, opts);
  }

  /** Opens an empty index that is gone with the page. */
  static createEmpty<const L extends FieldList>(
    opts: Omit<BrowserOpenOptions, "schema"> & { schema: IndexSchema<L> & { fields: L } },
  ): Promise<TalonBrowserIndex<DocOf<L>, IdOf<L>, L>>;
  static createEmpty<D extends object = DocInput, Id extends DocId = number>(
    opts?: BrowserOpenOptions,
  ): Promise<TalonBrowserIndex<D, Id>>;
  static async createEmpty(opts?: BrowserOpenOptions): Promise<TalonBrowserIndex<AnyDoc, DocId>> {
    checkBrowserOpenOptions("createEmpty", opts);
    return TalonBrowserIndex.#open(undefined, opts);
  }

  /**
   * Opens a pre-built single-file read-only binary bundle (`.tsb`, built by `talonsearch bundle`) directly
   * in memory without re-tokenizing or re-indexing documents. Accepts a URL string, `URL`, `ArrayBuffer`, or
   * typed array (`Uint8Array`).
   */
  static async openBundle<
    D extends object = AnyDoc,
    Id extends DocId = DocId,
    L extends FieldList = FieldList,
  >(source: BundleSource, opts?: OpenBundleOptions): Promise<TalonBrowserIndex<D, Id, L>> {
    checkIndexOptions("openBundle", opts, ["signal", "cjk"]);
    checkBoolean("openBundle", "cjk", opts?.cjk);
    let buffer: ArrayBuffer;
    if (typeof source === "string" || source instanceof URL) {
      if (typeof source === "string" && source === "") {
        throw new TypeError("openBundle(source) needs a URL, ArrayBuffer, or Uint8Array");
      }
      const signal = opts?.signal;
      let response: Response;
      try {
        response = await fetch(source, signal ? { signal } : undefined);
      } catch (e) {
        if (signal?.aborted) {
          throw e;
        }
        const why = e instanceof Error ? e.message : String(e);
        throw withCode(
          new Error(`failed to fetch bundle ${String(source)}: ${why}`, { cause: e }),
          "invalid_bundle",
        );
      }
      if (!response.ok) {
        throw withCode(
          new Error(`failed to fetch bundle ${String(source)}: HTTP ${response.status}`),
          "invalid_bundle",
        );
      }
      try {
        buffer = await response.arrayBuffer();
      } catch (e) {
        if (signal?.aborted) {
          throw e;
        }
        const why = e instanceof Error ? e.message : String(e);
        throw withCode(
          new Error(`failed to read bundle ${String(source)}: ${why}`, { cause: e }),
          "invalid_bundle",
        );
      }
    } else if (source instanceof ArrayBuffer) {
      // Copy so transferring to the worker does not detach a caller-owned ArrayBuffer.
      buffer = source.slice(0);
    } else if (ArrayBuffer.isView(source)) {
      buffer = new Uint8Array(source.buffer, source.byteOffset, source.byteLength).slice().buffer;
    } else {
      throw new TypeError("openBundle(source) needs a URL, ArrayBuffer, or Uint8Array");
    }
    const worker = new IndexWorker();
    try {
      await worker.ask({ op: "open_bundle", bytes: buffer, cjk: opts?.cjk }, [], [buffer]);
      const { fields } = (await stats(worker)).schema;
      return new TalonBrowserIndex<D, Id, L>(
        worker,
        fieldWith(fields ?? {}, "id", "text_id") ?? "id",
        true,
      );
    } catch (e) {
      worker.close(e as Error);
      throw e;
    }
  }

  static async #open(
    name: string | undefined,
    opts: BrowserOpenOptions | undefined,
  ): Promise<TalonBrowserIndex<AnyDoc, DocId>> {
    const schemaJson = opts?.schema && JSON.stringify(opts.schema);
    const resolvedWasmUrl = opts?.wasmUrl !== undefined ? resolveUrl(opts.wasmUrl) : undefined;
    const useWorker = opts?.worker !== false;
    const backend: IndexBackend = useWorker
      ? new IndexWorker(opts?.workerUrl)
      : await DirectBackend.open(schemaJson, resolvedWasmUrl, opts.wasmModule, opts.cjk === true);
    try {
      if (useWorker) {
        await backend.ask({
          op: "open",
          name,
          schema: schemaJson,
          wasmUrl: resolvedWasmUrl,
          wasmModule: opts?.wasmModule,
          cjk: opts?.cjk,
        });
      }
      const { fields } = (await stats(backend)).schema;
      return new TalonBrowserIndex<AnyDoc, DocId>(
        backend,
        fieldWith(fields ?? {}, "id", "text_id") ?? "id",
      );
    } catch (e) {
      backend.close(e as Error);
      throw e;
    }
  }

  /**
   * Deletes what this browser keeps under `name`, for example when a user logs out. Every page that has the
   * index open can find nothing in it any more.
   */
  static async deleteIndex(name: string): Promise<void> {
    if (typeof name !== "string" || name === "") {
      throw new TypeError("deleteIndex(name) needs the name that the documents are kept under");
    }
    try {
      await done(indexedDB.deleteDatabase(databaseName(name)));
    } catch (e) {
      const why = `the browser's storage failed: ${(e as Error).message}`;
      throw withCode(new Error(why, { cause: e }), "storage_unavailable");
    }
  }

  async #run<T>(
    op: "read" | "write" | "update",
    command: object | string,
    signals?: readonly (AbortSignal | null | undefined)[],
  ): Promise<T> {
    const text = typeof command === "string" ? command : JSON.stringify(command);
    const answer = JSON.parse(
      await this.#worker.ask<string>({ op, command: text }, signals),
    ) as T & {
      ok: boolean;
      code?: string;
      error?: string;
    };
    if (!answer.ok) {
      throw withCode(new Error(answer.error), answer.code);
    }
    return answer;
  }

  readonly #checkId = (doc: object): void => {
    assertDocId((doc as AnyDoc)[this.#idField]);
  };

  /** Whether this index was opened from a read-only pre-built bundle. */
  get isReadOnly(): boolean {
    return this.#readOnly;
  }

  #checkWritable(): void {
    if (this.#readOnly) {
      throw withCode(new Error("bundle index is read-only"), "read_only");
    }
  }

  /**
   * Adds or replaces documents: one, many, or any (async) iterable. Resolves to how many were written, once
   * they are kept. Large inputs are written in batches, so an error partway leaves the earlier batches.
   */
  async upsert(docs: D | Iterable<D> | AsyncIterable<D>): Promise<number> {
    this.#checkWritable();
    let count = 0;
    await sendBatches(
      docs,
      async (batch) => {
        count += (await this.#run<{ count: number }>("write", `{"op":"upsert","docs":${batch}}`))
          .count;
      },
      this.#checkId,
    );
    return count;
  }

  /**
   * Changes only the fields you pass. Takes an ID and its changes, or documents carrying their ID. IDs that
   * are not stored come back in `missing`.
   */
  async update(id: Id, changes: Partial<D>): Promise<UpdateReport>;
  async update(docs: Partial<D> | Iterable<Partial<D>>): Promise<UpdateReport>;
  async update(
    idOrDocs: Id | Partial<D> | Iterable<Partial<D>>,
    changes?: Partial<D>,
  ): Promise<UpdateReport> {
    this.#checkWritable();
    const out: UpdateReport = { count: 0, missing: [] };
    const add = async (command: object | string): Promise<void> => {
      const { count, missing } = await this.#run<UpdateReport>("update", command);
      out.count += count;
      out.missing.push(...missing);
    };
    if (typeof idOrDocs === "object") {
      await sendBatches(idOrDocs, (batch) => add(`{"op":"update","docs":${batch}}`), this.#checkId);
    } else {
      assertDocId(idOrDocs);
      if (changes === undefined) {
        throw new TypeError("update(id, changes) needs the fields to change");
      }
      await add({ op: "update", id: idOrDocs, changes });
    }
    return out;
  }

  /**
   * Makes the index match `docs` exactly: writes what changed and deletes what is missing. Nothing is
   * written or deleted unless every document arrives, and an empty input is refused unless `allowEmpty`.
   * Pass `filter` to limit which documents may be deleted.
   */
  async sync(docs: Iterable<D> | AsyncIterable<D>, opts: SyncOptions<L> = {}): Promise<SyncReport> {
    this.#checkWritable();
    const filter = JSON.stringify(syncFilter(opts));
    const sync = this.#syncs++;
    try {
      await sendBatches(
        docs,
        (batch) => this.#worker.ask({ op: "sync_docs", sync, docs: batch }),
        this.#checkId,
      );
      const allowEmpty = opts.allowEmpty ?? false;
      const answer = await this.#worker.ask<string>({ op: "sync", sync, filter, allowEmpty });
      return (JSON.parse(answer) as { sync: SyncReport }).sync;
    } catch (e) {
      // The first error matters more.
      this.#worker.ask({ op: "sync_end", sync }).catch(() => {});
      throw e;
    }
  }

  /** Deletes one document or many. IDs that are not stored are ignored. */
  async delete(ids: Id | Id[]): Promise<number> {
    this.#checkWritable();
    const list = Array.isArray(ids) ? ids : [ids];
    list.forEach(assertDocId);
    return (await this.#run<{ count: number }>("write", { op: "delete", ids: list })).count;
  }

  /**
   * Waits until the browser says that every write that finished before the call is on the disk. Without it, a
   * write survives the end of the page or the browser, but a power loss can undo the last few seconds.
   */
  persist(): Promise<void> {
    if (this.#readOnly) {
      return Promise.reject(withCode(new Error("bundle index is read-only"), "read_only"));
    }
    return this.#worker.ask({ op: "persist" });
  }

  async getDoc(id: Id): Promise<D | null> {
    assertDocId(id);
    return (await this.#run<{ doc?: D }>("read", { op: "get_doc", id })).doc ?? null;
  }

  /** One entry for each ID, in the same order, and `null` where there is no document. */
  async getDocs(ids: Id[]): Promise<(D | null)[]> {
    ids.forEach(assertDocId);
    return (await this.#run<{ docs: (D | null)[] }>("read", { op: "get_docs", ids })).docs;
  }

  async #searchPrepared(
    body: object,
    signals: readonly (AbortSignal | null | undefined)[] = [],
  ): Promise<SearchResponse<D, Id>> {
    for (const s of signals) {
      if (s?.aborted) {
        throw abortReason(s);
      }
    }
    const command = { op: "search", ...body };
    return (await this.#run<{ search: SearchResponse<D, Id> }>("read", command, signals)).search;
  }

  async search(query: string, opts: SimpleSearchOptions<L> = {}): Promise<SearchResponse<D, Id>> {
    checkSearchOptions(opts);
    const snap = snapshotOptions(opts);
    const signal = snap["signal"] as AbortSignal | null | undefined;
    // `null` is the same as none.
    const given = Object.entries(snap).filter(([, value]) => value !== null);
    return this.#searchPrepared({ q: query, ...searchBody(Object.fromEntries(given), "search") }, [
      signal,
    ]);
  }

  async searchStructured(request: SearchRequest<L>): Promise<SearchResponse<D, Id>> {
    checkRequest(request);
    const snap = snapshotOptions(request);
    const signal = snap["signal"] as AbortSignal | null | undefined;
    return this.#searchPrepared(searchBody(snap, "search"), [signal]);
  }

  async msearch(
    requests: MultiSearchItem<L>[],
    opts?: { signal?: AbortSignal },
  ): Promise<{ results: SearchResponse<D, Id>[] }> {
    const prepared = requests.map((request) => {
      checkRequest(request);
      const snap = snapshotOptions(request);
      const signal = snap["signal"] as AbortSignal | null | undefined;
      return { body: searchBody(snap, "search"), signal };
    });
    checkMsearchOptions(opts);
    const shared = opts?.signal;
    if (shared?.aborted) {
      throw abortReason(shared);
    }
    for (const item of prepared) {
      if (item.signal?.aborted) {
        throw abortReason(item.signal);
      }
    }
    return {
      results: await Promise.all(
        prepared.map((item) => this.#searchPrepared(item.body, [shared, item.signal])),
      ),
    };
  }

  /**
   * Finds the IDs of all documents that a search matches. Takes a search as text or a structured one. They
   * are not ranked: numbers rise.
   */
  async searchIds(query: string | IdsQuery, opts: IdsOptions<L> = {}): Promise<MatchingIds<Id>> {
    checkIdsOptions(opts);
    const snap = snapshotOptions(opts);
    const signal = snap["signal"] as AbortSignal | null | undefined;
    if (signal?.aborted) {
      throw abortReason(signal);
    }
    const search = typeof query === "string" ? { q: query } : { query };
    const request = JSON.stringify({ ...search, ...searchBody(snap, "searchIds") });
    return readIds<Id>(await this.#worker.ask<ArrayBuffer>({ op: "ids", request }, [signal]));
  }

  /**
   * Completes the last word of a search while someone types it: `annual le` to `annual leave`. Resolves to
   * whole searches, the best first.
   */
  async complete(query: string, opts: CompleteOptions<L> = {}): Promise<string[]> {
    checkCompleteOptions(opts);
    const snap = snapshotOptions(opts);
    const signal = snap["signal"] as AbortSignal | null | undefined;
    if (signal?.aborted) {
      throw abortReason(signal);
    }
    const command = { op: "complete", q: query, ...searchBody(snap, "complete") };
    return (await this.#run<{ completions: string[] }>("read", command, [signal])).completions;
  }

  stats(): Promise<BrowserStatsResponse> {
    return stats(this.#worker);
  }

  /** Ends the worker, which gives its memory back. What is kept stays. */
  close(): void {
    this.#worker.close(new Error("this TalonBrowserIndex is closed"));
  }

  [Symbol.dispose](): void {
    this.close();
  }
}

async function stats(worker: IndexBackend): Promise<BrowserStatsResponse> {
  const [answer, memory_bytes] = await Promise.all([
    worker.ask<string>({ op: "read", command: '{"op":"stats"}' }),
    worker.ask<number>({ op: "memory" }),
  ]);
  const { schema, documents } = JSON.parse(answer) as BrowserStatsResponse;
  return { schema, documents, memory_bytes };
}

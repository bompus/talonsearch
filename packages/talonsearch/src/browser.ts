/**
 * Search in the browser itself, without a server. The index is in the memory of a web worker, and its
 * documents can be kept in the browser's storage for the next visit.
 */
import { assertDocId, fieldWith, searchBody, sendBatches, syncFilter } from "./batch.ts";
import type { Asked, Question, Told } from "./browser/browser-worker.ts";
import { readIds } from "./ids.ts";
import { databaseName, done } from "./browser/kept-docs.ts";
import {
  checkCompleteOptions,
  checkIdsOptions,
  checkIndexOptions,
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

interface Waiting {
  resolve: (value: unknown) => void;
  reject: (error: Error) => void;
}

/** The worker of one index, which answers each question by its number. */
class IndexWorker {
  readonly #worker = new Worker(new URL("./browser/browser-worker.js", import.meta.url), {
    type: "module",
  });
  readonly #waiting = new Map<number, Waiting>();
  #asked = 0;
  #closed: Error | undefined;

  constructor() {
    this.#worker.onmessage = ({ data }: MessageEvent<Told>) => {
      const waiting = this.#waiting.get(data.id);
      this.#waiting.delete(data.id);
      if (data.ok) {
        waiting?.resolve(data.value);
      } else {
        waiting?.reject(withCode(new Error(data.error), data.code));
      }
    };
    // Nothing in the worker throws outside an answer, so it did not start.
    this.#worker.onerror = (event) => {
      const why = event.message || "is browser/browser-worker.js installed?";
      this.close(withCode(new Error(`the search worker did not start: ${why}`), "engine_stopped"));
    };
  }

  ask<T>(question: Question): Promise<T> {
    if (this.#closed) {
      return Promise.reject(this.#closed);
    }
    const asked: Asked = { ...question, id: this.#asked++ };
    return new Promise<T>((resolve, reject) => {
      this.#waiting.set(asked.id, { resolve: resolve as Waiting["resolve"], reject });
      this.#worker.postMessage(asked);
    });
  }

  close(why: Error): void {
    this.#closed ??= why;
    this.#worker.terminate();
    for (const { reject } of this.#waiting.values()) {
      reject(this.#closed);
    }
    this.#waiting.clear();
  }
}

function withCode(error: Error, code: string | undefined): Error {
  return Object.assign(error, { code });
}

/**
 * One index in the browser, typed by your document, its ID and the list of its fields. It has the calls of
 * `TalonIndex`. Open it with `openOrCreate` or `createEmpty`.
 *
 * An error that is not about a wrong call has a `code`: `invalid_request`, `storage_full`,
 * `storage_unavailable`, `schema_changed`, `index_deleted` or `engine_stopped`.
 */
export class TalonBrowserIndex<
  D extends object = DocInput,
  Id extends DocId = number,
  L extends FieldList = FieldList,
> {
  readonly #worker: IndexWorker;
  /** The field that holds the ID of a document. */
  readonly #idField: string;
  #syncs = 0;

  private constructor(worker: IndexWorker, idField: string) {
    this.#worker = worker;
    this.#idField = idField;
  }

  /**
   * Opens the index whose documents this browser keeps under `name`, or an empty one. All pages of the site
   * share them. Resolves once every kept document can be found. Without a `schema`, the one before counts;
   * with another one, the documents are indexed by it.
   */
  static openOrCreate<const L extends FieldList>(
    name: string,
    opts: { schema: IndexSchema<L> & { fields: L } },
  ): Promise<TalonBrowserIndex<DocOf<L>, IdOf<L>, L>>;
  static openOrCreate<D extends object = DocInput, Id extends DocId = number>(
    name: string,
    opts?: { schema?: IndexSchema },
  ): Promise<TalonBrowserIndex<D, Id>>;
  static async openOrCreate(
    name: string,
    opts?: { schema?: IndexSchema },
  ): Promise<TalonBrowserIndex<AnyDoc, DocId>> {
    if (typeof name !== "string" || name === "") {
      throw new TypeError(
        "openOrCreate(name, { schema }) needs a name to keep the documents under",
      );
    }
    checkIndexOptions("openOrCreate", opts, ["schema"]);
    return TalonBrowserIndex.#open(name, opts?.schema);
  }

  /** Opens an empty index that is gone with the page. */
  static createEmpty<const L extends FieldList>(opts: {
    schema: IndexSchema<L> & { fields: L };
  }): Promise<TalonBrowserIndex<DocOf<L>, IdOf<L>, L>>;
  static createEmpty<D extends object = DocInput, Id extends DocId = number>(opts?: {
    schema?: IndexSchema;
  }): Promise<TalonBrowserIndex<D, Id>>;
  static async createEmpty(opts?: {
    schema?: IndexSchema;
  }): Promise<TalonBrowserIndex<AnyDoc, DocId>> {
    checkIndexOptions("createEmpty", opts, ["schema"]);
    return TalonBrowserIndex.#open(undefined, opts?.schema);
  }

  static async #open(
    name: string | undefined,
    schema: IndexSchema | undefined,
  ): Promise<TalonBrowserIndex<AnyDoc, DocId>> {
    const worker = new IndexWorker();
    try {
      await worker.ask({ op: "open", name, schema: schema && JSON.stringify(schema) });
      const { fields } = (await stats(worker)).schema;
      return new TalonBrowserIndex<AnyDoc, DocId>(
        worker,
        fieldWith(fields ?? {}, "id", "text_id") ?? "id",
      );
    } catch (e) {
      worker.close(e as Error);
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

  async #run<T>(op: "read" | "write" | "update", command: object | string): Promise<T> {
    const text = typeof command === "string" ? command : JSON.stringify(command);
    const answer = JSON.parse(await this.#worker.ask<string>({ op, command: text })) as T & {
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

  /**
   * Adds or replaces documents: one, many, or any (async) iterable. Resolves to how many were written, once
   * they are kept. Large inputs are written in batches, so an error partway leaves the earlier batches.
   */
  async upsert(docs: D | Iterable<D> | AsyncIterable<D>): Promise<number> {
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
    const list = Array.isArray(ids) ? ids : [ids];
    list.forEach(assertDocId);
    return (await this.#run<{ count: number }>("write", { op: "delete", ids: list })).count;
  }

  /**
   * Waits until the browser says that every write that finished before the call is on the disk. Without it, a
   * write survives the end of the page or the browser, but a power loss can undo the last few seconds.
   */
  persist(): Promise<void> {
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

  async #search(request: object): Promise<SearchResponse<D, Id>> {
    const command = { op: "search", ...searchBody(request) };
    return (await this.#run<{ search: SearchResponse<D, Id> }>("read", command)).search;
  }

  async search(query: string, opts: SimpleSearchOptions<L> = {}): Promise<SearchResponse<D, Id>> {
    checkSearchOptions(opts);
    // `null` is the same as none.
    const given = Object.entries(opts).filter(([, value]) => value !== null);
    return this.#search({ q: query, ...Object.fromEntries(given) });
  }

  async searchStructured(request: SearchRequest<L>): Promise<SearchResponse<D, Id>> {
    checkRequest(request);
    return this.#search(request);
  }

  async msearch(requests: MultiSearchItem<L>[]): Promise<{ results: SearchResponse<D, Id>[] }> {
    requests.forEach(checkRequest);
    return { results: await Promise.all(requests.map((request) => this.#search(request))) };
  }

  /**
   * Finds the IDs of all documents that a search matches. Takes a search as text or a structured one. They
   * are not ranked: numbers rise.
   */
  async searchIds(query: string | IdsQuery, opts: IdsOptions<L> = {}): Promise<MatchingIds<Id>> {
    checkIdsOptions(opts);
    const search = typeof query === "string" ? { q: query } : { query };
    const request = JSON.stringify({ ...search, ...searchBody(opts) });
    return readIds<Id>(await this.#worker.ask<ArrayBuffer>({ op: "ids", request }));
  }

  /**
   * Completes the last word of a search while someone types it: `annual le` to `annual leave`. Resolves to
   * whole searches, the best first.
   */
  async complete(query: string, opts: CompleteOptions<L> = {}): Promise<string[]> {
    checkCompleteOptions(opts);
    const command = { op: "complete", q: query, ...searchBody(opts) };
    return (await this.#run<{ completions: string[] }>("read", command)).completions;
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

async function stats(worker: IndexWorker): Promise<BrowserStatsResponse> {
  const [answer, memory_bytes] = await Promise.all([
    worker.ask<string>({ op: "read", command: '{"op":"stats"}' }),
    worker.ask<number>({ op: "memory" }),
  ]);
  const { schema, documents } = JSON.parse(answer) as BrowserStatsResponse;
  return { schema, documents, memory_bytes };
}

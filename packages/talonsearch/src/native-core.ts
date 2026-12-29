import { existsSync } from "node:fs";
import { assertDocId, checkTenant, MAX_BATCH_DOCS, syncFilter, tenantFilters } from "./batch.ts";
import { readIndexConfig } from "./config.ts";
import { readIds } from "./ids.ts";
import { NO_ROOM, writeJson } from "./json-bytes.ts";
import {
  checkHttpRequest,
  checkCompleteOptions,
  checkIdsOptions,
  checkIndexOptions,
  checkSearchOptions,
  checkSearchRequest,
  SEARCH_OPTIONS,
} from "./options.ts";
import type {
  AnyDoc,
  CompleteOptions,
  DocId,
  DocInput,
  FilterSpec,
  IdsOptions,
  IdsQuery,
  IndexesSearchResponse,
  IndexSchema,
  MatchingIds,
  MultiSearchItem,
  NativeStatsResponse,
  QueryKind,
  SearchHit,
  SearchRequest,
  SearchResponse,
  SegmentMeta,
  SimpleSearchOptions,
  SyncOptions,
  SyncReport,
  UpdateReport,
} from "./types.ts";

interface FfiResponse {
  ok: boolean;
  code?: string;
  search?: unknown;
  completions?: string[];
  doc?: unknown;
  docs?: unknown;
  schema?: IndexSchema;
  meta?: SegmentMeta;
  documents?: number;
  l0_docs?: number;
  segment_count?: number;
  count?: number;
  missing?: DocId[];
  sync_id?: string;
  sync?: SyncReport;
  error?: string;
}

const FAST_MAX_LIMIT = 256;
/** The most indexes in one search. */
const MAX_INDEXES = 64;
const FLAG_EXACT_TOTAL = 1;
const FLAG_PROXIMITY_BOOST = 2;
const FLAG_HAS_TENANT = 4;
const FLAG_HAS_YEAR_MIN = 8;
const FLAG_HAS_YEAR_MAX = 16;
const MAX_U32 = 0xffff_ffff;
const FAST_NUMBERS = new Set(["tenant_id", "year_min", "year_max"]);
const FAST_TEXTS = new Set(["status", "category"]);
/** High half of the first integer past `Number.MAX_SAFE_INTEGER`. */
const UNSAFE_HIGH = 0x20_0000;
/** The flag bits for each sort order. No prototype, so names like `toString` are not found. */
const FAST_SORTS: Record<string, number | undefined> = Object.assign(Object.create(null), {
  relevance: 0,
  id_asc: 32,
  id_desc: 64,
  year_desc: 96,
  year_asc: 128,
});
const textEncoder = new TextEncoder();

/**
 * Whether the binary call can say exactly this. The engine reads any other filter as JSON.
 * `checkSearchOptions` has refused all but plain objects before.
 */
function isFastFilter(filter: object | null | undefined): boolean {
  let isFast = true;
  for (const key in filter) {
    const v = (filter as Record<string, unknown>)[key];
    if (v === undefined) {
      continue;
    }
    if (typeof v === "string") {
      if (v.includes("\0")) {
        throw new RangeError(`filter.${key} must not contain NUL bytes`);
      }
      isFast &&= FAST_TEXTS.has(key);
    } else if (typeof v === "number" && Number.isFinite(v)) {
      isFast &&= FAST_NUMBERS.has(key) && Number.isInteger(v) && v >= 0 && v <= MAX_U32;
    } else if (typeof v === "number" || typeof v === "function" || typeof v === "symbol") {
      // JSON would drop it, or make it null, and the search would find too much.
      throw new TypeError(`filter.${key} cannot be ${String(v)}`);
    } else {
      isFast = false;
    }
  }
  return isFast;
}

/** Reads the 64-bit integer in `slot`, which the engine writes low half first. */
function joinHalves(halves: Uint32Array, slot: number, label: string): number {
  const low = halves[slot * 2] ?? 0;
  const high = halves[slot * 2 + 1] ?? 0;
  if (high >= UNSAFE_HIGH) {
    throw new RangeError(
      `${label} ${(BigInt(high) << 32n) | BigInt(low)} exceeds Number.MAX_SAFE_INTEGER (${Number.MAX_SAFE_INTEGER})`,
    );
  }
  return high * 0x1_0000_0000 + low;
}

export type FastSearchInvoker = (
  query: string,
  limit: number,
  flags: number,
  tenantId: number,
  yearMin: number,
  yearMax: number,
  status: string | null,
  category: string | null,
) => number;

export interface NativeBuildInfo {
  version: string;
  git_sha: string;
  build_version: string;
  /** The zstd that packs stored documents. Each reads what the other wrote. */
  zstd: "bun" | "c";
}

export interface NativeBackend {
  version(): string;
  buildInfo(): NativeBuildInfo;
  createEmpty(indexDir: string, schemaJson: string): unknown;
  openOrCreate(indexDir: string, schemaJson: string): unknown;
  buildAndOpen(jsonlPath: string, indexDir: string, schemaJson: string, threads: number): unknown;
  open(indexDir: string): unknown;
  upgrade(indexDir: string): unknown;
  openReadOnlyLive(indexDir: string): unknown;
  /** Prebinds handle + typed-array pointers once per instance so hot queries do zero WeakMap lookups. */
  bindFastSearch(
    handle: unknown,
    outIds: BigUint64Array,
    outScores: Float32Array,
    outTotal: BigUint64Array,
  ): FastSearchInvoker;
  /** `command` is JSON as `cstr` makes it: UTF-8 with a zero byte at the end. It is not kept. */
  execJson(handle: unknown, command: Uint8Array): string | null;
  /** The same for several indexes, which `command` names in the order of `handles`. */
  execJsonSeveral(handles: unknown[], command: Uint8Array): string | null;
  /** Takes a command in the same form, and returns what `readIds` reads. */
  searchIds(handle: unknown, command: Uint8Array): ArrayBuffer;
  close(handle: unknown): void;
  lastError(): string | null;
}

export function nativeLibFilename(platform: string = process.platform): string {
  if (platform === "darwin") {
    return "libtalonsearch_ffi.dylib";
  }
  if (platform === "win32") {
    return "talonsearch_ffi.dll";
  }
  return "libtalonsearch_ffi.so";
}

/** The library that `TALONSEARCH_LIB_PATH` names, or nothing when it is not set or empty. */
export function libPathFromEnv(): string | undefined {
  const file = process.env["TALONSEARCH_LIB_PATH"];
  if (file && !existsSync(file)) {
    throw new Error(`TALONSEARCH_LIB_PATH names a file that does not exist: ${file}`);
  }
  return file || undefined;
}

export function cstr(s: string): Uint8Array {
  return Buffer.from(`${s}\0`, "utf8");
}

/**
 * Call this after a native call that reads `buffers`. The engine only has their addresses, which do
 * not stop the garbage collector from freeing them during the call. Reading them here does.
 */
export function keepAlive(...buffers: Uint8Array[]): void {
  // The last byte of each buffer goes into the result, so no read can be skipped as unused.
  for (const b of buffers) {
    bytesRead = (bytesRead + (b.at(-1) ?? 0) + 1) % MAX_U32;
  }
}
/** Exported so that the reads above have an effect. */
export let bytesRead = 0;

export function encodeCStringInto(input: string, scratch: Uint8Array): Uint8Array {
  const maxBytes = input.length * 3 + 1;
  const buf = maxBytes <= scratch.byteLength ? scratch : new Uint8Array(new ArrayBuffer(maxBytes));
  const { written } = textEncoder.encodeInto(input, buf);
  buf[written] = 0;
  return buf;
}

const MAX_COMMAND_BYTES = 16 * 1024 * 1024;
/** `]`, `}` and the zero that ends a command. */
const COMMAND_END = 3;
const MAX_KEPT_BYTES = 4 * 1024 * 1024;
let keptBuffer: Buffer | undefined;

/**
 * Sends documents in commands of the form `head`, then a JSON array of them, then `}`. Each document is
 * written straight into one buffer. The text of a whole batch would stay in memory until the garbage
 * collector runs, which is many batches later.
 */
export function sendDocs(
  docs: Iterable<object>,
  head: string,
  send: (command: Uint8Array) => void,
): void {
  // Taken, because `docs` can be a generator that writes to an index itself.
  let buf = keptBuffer ?? Buffer.allocUnsafeSlow(64 * 1024);
  keptBuffer = undefined;
  const start = buf.write(`${head}[`);
  let at = start;
  let count = 0;
  const flush = () => {
    // The first replaces a comma.
    buf[at - 1] = 0x5d; // ]
    buf[at] = 0x7d; // }
    buf[at + 1] = 0;
    send(buf.subarray(0, at + 2));
    at = start;
    count = 0;
  };
  try {
    for (const doc of docs) {
      let end = writeJson(doc, buf, at);
      while (
        end === NO_ROOM ||
        end + COMMAND_END > buf.length ||
        (count > 0 && end + COMMAND_END > MAX_COMMAND_BYTES)
      ) {
        if (count > 0 && buf.length >= MAX_COMMAND_BYTES) {
          flush();
        } else {
          const larger = Buffer.allocUnsafeSlow(buf.length * 2);
          larger.set(buf.subarray(0, at));
          buf = larger;
        }
        end = writeJson(doc, buf, at);
      }
      at = end;
      buf[at] = 0x2c; // ,
      at += 1;
      count += 1;
      if (count === MAX_BATCH_DOCS) {
        flush();
      }
    }
    if (count > 0) {
      flush();
    }
  } finally {
    if (buf.length <= MAX_KEPT_BYTES) {
      keptBuffer = buf;
    }
  }
}

/** The error of a search over the binary call, which has only the text of it. */
export function fastError(text: string): Error {
  const code = text.includes(" ms (`search_timeout_ms`)") ? { code: "search_timeout" } : {};
  return Object.assign(new Error(`talonsearch: ${text}`), code);
}

function readAnswer(raw: string | null): FfiResponse {
  if (!raw) {
    throw new Error("the native library returned nothing");
  }
  const parsed = JSON.parse(raw) as FfiResponse;
  if (!parsed.ok) {
    const { code, error } = parsed;
    throw Object.assign(new Error(error ?? "talonsearch native error"), { code });
  }
  return parsed;
}

/**
 * Shared in-process native client core used by both the universal (`talonsearch/native` default)
 * and zero-dynamic-require Bun AOT (`talonsearch/native` `"bun"` condition) entry points.
 */
export class TalonNativeIndexBase<D extends object = DocInput, Id extends DocId = number> {
  private readonly backend: NativeBackend;
  private handle: unknown;
  // Over their own ArrayBuffers, because the engine keeps their addresses and Bun may otherwise
  // move the memory of a small typed array.
  private readonly fastIds = new BigUint64Array(new ArrayBuffer(FAST_MAX_LIMIT * 8));
  private readonly fastScores = new Float32Array(new ArrayBuffer(FAST_MAX_LIMIT * 4));
  private readonly fastTotal = new BigUint64Array(new ArrayBuffer(8));
  /** The same memory as 32-bit halves, because creating a BigInt for each hit is slow. */
  private readonly fastIdHalves = new Uint32Array(this.fastIds.buffer);
  private readonly fastTotalHalves = new Uint32Array(this.fastTotal.buffer);
  private fastSearch: FastSearchInvoker | null;
  /** The binary fast path returns integer IDs, so string-ID indexes always use JSON. */
  private readonly stringIds: boolean;
  /** The field that holds the ID of a document. */
  private readonly idField: string;
  /** The filter keys that name the tenant. */
  private readonly tenantKeys: string[];

  constructor(backend: NativeBackend, handle: unknown) {
    this.backend = backend;
    this.handle = handle;
    this.fastSearch = backend.bindFastSearch(handle, this.fastIds, this.fastScores, this.fastTotal);
    const schema = this.exec({ op: "stats" }).schema;
    this.stringIds = schema?.id_type === "string";
    this.idField = schema?.fields?.id ?? "id";
    this.tenantKeys = tenantFilters(schema);
  }

  protected static requireHandle(
    backend: NativeBackend,
    label: string,
    fn: (b: NativeBackend) => unknown,
  ): unknown {
    const h = fn(backend);
    if (!h) {
      const detail = backend.lastError();
      throw new Error(`${label} failed${detail ? `: ${detail}` : ""}`);
    }
    return h;
  }

  private exec(payload: unknown): FfiResponse {
    return this.execRaw(cstr(JSON.stringify(payload)));
  }

  private execRaw(command: Uint8Array): FfiResponse {
    if (!this.handle) {
      throw new Error("TalonNativeIndex handle is closed");
    }
    return readAnswer(this.backend.execJson(this.handle, command));
  }

  /** Searches several indexes as one, or completes a word from all of them. */
  protected static execSeveral<D extends object, Id extends DocId>(
    indexes: Record<string, TalonNativeIndexBase<D, Id>>,
    command: { op: string; filter?: object | null | undefined },
  ): FfiResponse {
    const named = Object.entries(indexes);
    const [first] = named;
    if (!first || named.length > MAX_INDEXES) {
      const count = named.length;
      throw new RangeError(`a search takes 1 to ${MAX_INDEXES} indexes; this one names ${count}`);
    }
    // Refuses values that JSON would drop.
    isFastFilter(command.filter);
    named.forEach(([, index]) => checkTenant(command.filter, index.tenantKeys));
    const text = cstr(JSON.stringify({ ...command, indexes: named.map(([name]) => name) }));
    // Last, because the caller's `toJSON` or a getter in the request can close an index.
    const { backend } = first[1];
    const handles = named.map(([name, index]) => {
      if (!index.handle) {
        throw new Error(`index '${name}' is closed`);
      }
      if (index.backend !== backend) {
        throw new Error(`index '${name}' was opened with another native library`);
      }
      return index.handle;
    });
    return readAnswer(backend.execJsonSeveral(handles, text));
  }

  private fastResponse(count: number): SearchResponse<D, Id> {
    const hits = new Array<SearchHit<D, Id>>(count);
    for (let i = 0; i < count; i++) {
      hits[i] = {
        id: joinHalves(this.fastIdHalves, i, "hit.id") as Id,
        score: this.fastScores[i] ?? 0,
      };
    }
    return { hits, total_hits: joinHalves(this.fastTotalHalves, 0, "total_hits") };
  }

  search(query: string, opts?: SimpleSearchOptions): SearchResponse<D, Id> {
    if (!this.handle || !this.fastSearch) {
      throw new Error("TalonNativeIndex handle is closed");
    }
    if (query.includes("\0")) {
      throw new RangeError("query must not contain NUL bytes");
    }
    if (opts === undefined && !this.stringIds) {
      const count = this.fastSearch(query, 20, FLAG_PROXIMITY_BOOST, 0, 0, 0, null, null);
      return this.fastResponse(count);
    }
    opts ??= {};
    checkSearchOptions(opts);
    checkTenant(opts.filter, this.tenantKeys);
    const rawLimit = opts.limit ?? 20;
    const limit = Number.isFinite(rawLimit) ? Math.max(1, Math.trunc(rawLimit)) : 20;
    const offset =
      opts.offset && Number.isFinite(opts.offset) ? Math.max(0, Math.trunc(opts.offset)) : 0;
    const f = opts.filter as FilterSpec | null | undefined;
    // Before the other options, as it also refuses some values.
    const isFast = isFastFilter(f);
    const sort = FAST_SORTS[opts.sort_by ?? "relevance"];
    if (
      !opts.need_facets &&
      opts.facets == null &&
      opts.sort == null &&
      opts.after == null &&
      !opts.highlight &&
      !opts.include_docs &&
      !opts.explain &&
      !opts.profile &&
      !opts.correct_typos &&
      !opts.suggest_spelling &&
      !opts.strict_syntax &&
      opts.field_weights == null &&
      sort !== undefined &&
      (opts.exclude_terms == null ||
        (Array.isArray(opts.exclude_terms) && opts.exclude_terms.length === 0)) &&
      !opts.highlight_pre &&
      !opts.highlight_post &&
      opts.snippet_chars === undefined &&
      opts.search_timeout_ms === undefined &&
      !this.stringIds &&
      isFast &&
      offset === 0 &&
      limit <= FAST_MAX_LIMIT
    ) {
      let flags: number = sort;
      if (opts.need_exact_total) {
        flags |= FLAG_EXACT_TOTAL;
      }
      if (opts.enable_proximity_boost ?? true) {
        flags |= FLAG_PROXIMITY_BOOST;
      }
      let tenantId = 0;
      let yearMin = 0;
      let yearMax = 0;
      if (f?.tenant_id !== undefined) {
        tenantId = f.tenant_id;
        flags |= FLAG_HAS_TENANT;
      }
      if (f?.year_min !== undefined) {
        yearMin = f.year_min;
        flags |= FLAG_HAS_YEAR_MIN;
      }
      if (f?.year_max !== undefined) {
        yearMax = f.year_max;
        flags |= FLAG_HAS_YEAR_MAX;
      }

      const count = this.fastSearch(
        query,
        limit,
        flags,
        tenantId,
        yearMin,
        yearMax,
        f?.status ?? null,
        f?.category ?? null,
      );

      return this.fastResponse(count);
    }

    // Only what the caller gave, as reading each option takes time. `null` is the same as none.
    const given: Record<string, unknown> = {};
    for (const name of SEARCH_OPTIONS) {
      const value: unknown = opts[name];
      if (value !== undefined && value !== null) {
        given[name] = value;
      }
    }
    const r = this.exec({
      op: "search_parsed",
      query,
      ...given,
      limit,
      offset,
    });
    return (r.search as SearchResponse<D, Id> | undefined) ?? { hits: [], total_hits: 0 };
  }

  searchStructured(request: SearchRequest): SearchResponse<D, Id> {
    checkSearchRequest(request);
    checkTenant(request.filter, this.tenantKeys);
    const r = this.exec({ op: "search", request });
    return (r.search as SearchResponse<D, Id> | undefined) ?? { hits: [], total_hits: 0 };
  }

  msearch(requests: MultiSearchItem[]): { results: SearchResponse<D, Id>[] } {
    // Before the spread below, which leaves out what a class inherits.
    requests.forEach(checkHttpRequest);
    const results = requests.map((item) => {
      if ("q" in item) {
        const { q, ...opts } = item;
        return this.search(q, opts);
      }
      return this.searchStructured(item);
    });
    return { results };
  }

  /**
   * Finds the IDs of all documents that a search matches, for a database that filters, sorts and pages
   * them itself. Takes a search as text or a structured one. They are not ranked: numbers rise.
   */
  searchIds(query: string | IdsQuery, opts: IdsOptions = {}): MatchingIds<Id> {
    checkIdsOptions(opts);
    checkTenant(opts.filter, this.tenantKeys);
    // Refuses values that JSON would drop.
    isFastFilter(opts.filter);
    if (!this.handle) {
      throw new Error("TalonNativeIndex handle is closed");
    }
    const search = typeof query === "string" ? { q: query } : { query };
    const command = cstr(JSON.stringify({ ...search, ...opts }));
    return readIds<Id>(this.backend.searchIds(this.handle, command));
  }

  /**
   * Completes the last word of a search while someone types it: `annual le` to `annual leave`.
   * Returns whole searches, the best first.
   */
  complete(query: string, opts: CompleteOptions = {}): string[] {
    checkCompleteOptions(opts);
    checkTenant(opts.filter, this.tenantKeys);
    return this.exec({ op: "complete", q: query, ...opts }).completions ?? [];
  }

  /** Runs a command for one document or many, in batches. `head` is its JSON up to the documents. */
  private execBatches(docs: object, head: string, done?: (r: FfiResponse) => void): void {
    const source = (Symbol.iterator in docs ? docs : [docs]) as Iterable<object>;
    sendDocs(this.withIds(source), head, (command) => {
      const r = this.execRaw(command);
      done?.(r);
    });
  }

  private *withIds(docs: Iterable<object>): Iterable<object> {
    for (const doc of docs) {
      assertDocId((doc as AnyDoc)[this.idField]);
      yield doc;
    }
  }

  /**
   * Adds or replaces documents: one, many, or any iterable. Returns how many were written. Large
   * inputs are written in batches, so an error partway leaves the earlier batches written.
   */
  upsert(docs: D | Iterable<D>): number {
    if (!(Symbol.iterator in docs)) {
      assertDocId((docs as AnyDoc)[this.idField]);
      const json = JSON.stringify(docs);
      return this.execRaw(cstr(`{"op":"upsert","docs":[${json}]}`)).count ?? 0;
    }
    let count = 0;
    this.execBatches(docs, '{"op":"upsert","docs":', (r) => {
      count += r.count ?? 0;
    });
    return count;
  }

  /**
   * Changes only the fields you pass. Takes an ID and its changes, or documents carrying their
   * ID. IDs that are not stored come back in `missing`.
   */
  update(id: Id, changes: Partial<D>): UpdateReport;
  update(docs: Partial<D> | Iterable<Partial<D>>): UpdateReport;
  update(idOrDocs: Id | Partial<D> | Iterable<Partial<D>>, changes?: Partial<D>): UpdateReport {
    if (typeof idOrDocs !== "object") {
      assertDocId(idOrDocs);
      const r = this.exec({ op: "update", id: idOrDocs, changes });
      return { count: r.count ?? 0, missing: r.missing ?? [] };
    }
    const out: UpdateReport = { count: 0, missing: [] };
    this.execBatches(idOrDocs, '{"op":"update","docs":', (r) => {
      out.count += r.count ?? 0;
      out.missing.push(...(r.missing ?? []));
    });
    return out;
  }

  /**
   * Makes the index match `docs` exactly: writes what changed and deletes what is missing.
   * Nothing is deleted unless every document arrives, and an empty input is refused unless
   * `allowEmpty`. Pass `filter` to limit which documents may be deleted.
   */
  sync(docs: Iterable<D>, opts: SyncOptions = {}): SyncReport {
    const { sync_id: syncId } = this.exec({ op: "sync_begin", filter: syncFilter(opts) });
    const id = JSON.stringify(syncId);
    try {
      this.execBatches(docs, `{"op":"sync_put","sync_id":${id},"docs":`);
      const allowEmpty = opts.allowEmpty ?? false;
      const r = this.exec({ op: "sync_commit", sync_id: syncId, allow_empty: allowEmpty });
      if (!r.sync) {
        throw new Error("sync returned no report");
      }
      return r.sync;
    } catch (err) {
      try {
        this.exec({ op: "sync_abort", sync_id: syncId });
      } catch {
        // The original error matters more, and an abandoned sync deletes nothing.
      }
      throw err;
    }
  }

  getDoc(id: Id): D | null {
    assertDocId(id);
    return (this.exec({ op: "get_doc", id }).doc as D | undefined) ?? null;
  }

  getDocs(ids: Id[]): (D | null)[] {
    ids.forEach(assertDocId);
    return (this.exec({ op: "get_docs", ids }).docs as (D | null)[] | undefined) ?? [];
  }

  /** Deletes one document or many. IDs that are not stored are ignored. */
  delete(ids: Id | Id[]): number {
    const list = Array.isArray(ids) ? ids : [ids];
    list.forEach(assertDocId);
    return this.exec({ op: "delete", ids: list }).count ?? 0;
  }

  /**
   * Waits until every write that finished before the call survives a power loss. Without it, a
   * write survives a crash of this program, but a power loss can undo the last few seconds.
   */
  persist(): void {
    this.exec({ op: "persist" });
  }

  flush(threads?: number): SegmentMeta {
    const payload = threads !== undefined ? { op: "flush_l0", threads } : { op: "flush_l0" };
    const r = this.exec(payload);
    if (!r.meta) {
      throw new Error("flush returned no metadata");
    }
    return r.meta;
  }

  compact(threads?: number): SegmentMeta {
    const payload = threads !== undefined ? { op: "compact", threads } : { op: "compact" };
    const r = this.exec(payload);
    if (!r.meta) {
      throw new Error("compact returned no metadata");
    }
    return r.meta;
  }

  stats(): NativeStatsResponse {
    const r = this.exec({ op: "stats" });
    if (!r.meta) {
      throw new Error("stats returned no metadata");
    }
    return {
      schema: r.schema ?? {},
      meta: r.meta,
      documents: r.documents ?? 0,
      l0_docs: r.l0_docs ?? 0,
      segment_count: r.segment_count ?? 1,
    };
  }

  close(): void {
    if (this.handle) {
      this.backend.close(this.handle);
      this.handle = null;
      this.fastSearch = null;
    }
  }

  [Symbol.dispose](): void {
    this.close();
  }
}

/** The static methods and constructor of `TalonNativeIndex`, the same for every entry point. */
export interface NativeIndexClass {
  /** Internal: open an index with one of the static methods instead. */
  new <D extends object = DocInput, Id extends DocId = number>(
    backend: NativeBackend,
    handle: unknown,
  ): TalonNativeIndexBase<D, Id>;
  /** Return the embedded native library build version (`"<semver>+<git_sha>"`). */
  version(libPath?: string): string;
  /** Return structured native library build provenance (`{ version, git_sha, build_version }`). */
  buildInfo(libPath?: string): NativeBuildInfo;
  /** Create a brand-new empty index (throws if `indexDir` already contains an index). */
  createEmpty<D extends object = DocInput, Id extends DocId = number>(
    indexDir: string,
    opts?: { schema?: IndexSchema; libPath?: string },
  ): TalonNativeIndexBase<D, Id>;
  /** Open an existing index in read-write mode, or create a new empty one if absent. */
  openOrCreate<D extends object = DocInput, Id extends DocId = number>(
    indexDir: string,
    opts?: { schema?: IndexSchema; libPath?: string },
  ): TalonNativeIndexBase<D, Id>;
  /**
   * Opens an index described in `talonsearch.json`, creating it if absent. Use `readOnly` when a
   * server or another process writes to it.
   */
  fromConfig<D extends object = DocInput, Id extends DocId = number>(
    name: string,
    opts?: { config?: string; readOnly?: boolean; libPath?: string },
  ): TalonNativeIndexBase<D, Id>;
  buildAndOpen<D extends object = DocInput, Id extends DocId = number>(
    jsonlPath: string,
    indexDir: string,
    opts?: { schema?: IndexSchema; threads?: number; libPath?: string },
  ): TalonNativeIndexBase<D, Id>;
  open<D extends object = DocInput, Id extends DocId = number>(
    indexDir: string,
    opts?: { libPath?: string },
  ): TalonNativeIndexBase<D, Id>;
  /**
   * `open`, for an index that an earlier version of TalonSearch may have made. It is built again from its
   * own texts then, which takes about as long as adding its documents, and until it is whole the old one
   * stays as it is.
   */
  upgrade<D extends object = DocInput, Id extends DocId = number>(
    indexDir: string,
    opts?: { libPath?: string },
  ): TalonNativeIndexBase<D, Id>;
  /**
   * Open a writer's index directory in zero-IPC `read_only_live` mode.
   * Automatically reflects live L0 WAL writes, flushes, and L1 compactions via `state.shm`.
   */
  openReadOnlyLive<D extends object = DocInput, Id extends DocId = number>(
    indexDir: string,
    opts?: { libPath?: string },
  ): TalonNativeIndexBase<D, Id>;
  /**
   * Searches several open indexes as if they were one, for example one for each year. Takes a search as
   * text or a structured one. Each hit says which `index` it is from, by the name it has in `indexes`. A
   * filter holds in all of them.
   */
  searchIndexes<D extends object = DocInput, Id extends DocId = number>(
    indexes: Record<string, TalonNativeIndexBase<D, Id>>,
    query: string | QueryKind,
    opts?: SimpleSearchOptions,
  ): IndexesSearchResponse<D, Id>;
  /** Completes the last word of a search from several open indexes. See `complete`. */
  completeIndexes<D extends object = DocInput, Id extends DocId = number>(
    indexes: Record<string, TalonNativeIndexBase<D, Id>>,
    query: string,
    opts?: CompleteOptions,
  ): string[];
}

/** Makes an entry point's `TalonNativeIndex` from its way of loading the native library. */
export function nativeIndexClass(
  loadBackend: (libPath?: string) => NativeBackend,
): NativeIndexClass {
  class TalonNativeIndex<
    D extends object = DocInput,
    Id extends DocId = number,
  > extends TalonNativeIndexBase<D, Id> {
    private static openWith<D extends object, Id extends DocId>(
      libPath: string | undefined,
      label: string,
      fn: (b: NativeBackend) => unknown,
    ): TalonNativeIndex<D, Id> {
      const backend = loadBackend(libPath);
      const handle = TalonNativeIndexBase.requireHandle(backend, label, fn);
      return new TalonNativeIndex<D, Id>(backend, handle);
    }

    static version(libPath?: string): string {
      return loadBackend(libPath).version();
    }

    static buildInfo(libPath?: string): NativeBuildInfo {
      return loadBackend(libPath).buildInfo();
    }

    static createEmpty<D extends object = DocInput, Id extends DocId = number>(
      indexDir: string,
      opts?: { schema?: IndexSchema; libPath?: string },
    ): TalonNativeIndex<D, Id> {
      checkIndexOptions("createEmpty", opts, ["schema", "libPath"]);
      const schemaJson = opts?.schema ? JSON.stringify(opts.schema) : "";
      return TalonNativeIndex.openWith<D, Id>(
        opts?.libPath,
        `talon_create_empty(${indexDir})`,
        (b) => b.createEmpty(indexDir, schemaJson),
      );
    }

    static openOrCreate<D extends object = DocInput, Id extends DocId = number>(
      indexDir: string,
      opts?: { schema?: IndexSchema; libPath?: string },
    ): TalonNativeIndex<D, Id> {
      checkIndexOptions("openOrCreate", opts, ["schema", "libPath"]);
      const schemaJson = opts?.schema ? JSON.stringify(opts.schema) : "";
      return TalonNativeIndex.openWith<D, Id>(
        opts?.libPath,
        `talon_open_or_create(${indexDir})`,
        (b) => b.openOrCreate(indexDir, schemaJson),
      );
    }

    static fromConfig<D extends object = DocInput, Id extends DocId = number>(
      name: string,
      opts?: { config?: string; readOnly?: boolean; libPath?: string },
    ): TalonNativeIndex<D, Id> {
      checkIndexOptions("fromConfig", opts, ["config", "readOnly", "libPath"]);
      const { dir, schema } = readIndexConfig(name, opts?.config);
      const libPath = opts?.libPath;
      return opts?.readOnly
        ? TalonNativeIndex.openReadOnlyLive<D, Id>(dir, { libPath })
        : TalonNativeIndex.openOrCreate<D, Id>(dir, { schema, libPath });
    }

    static buildAndOpen<D extends object = DocInput, Id extends DocId = number>(
      jsonlPath: string,
      indexDir: string,
      opts?: { schema?: IndexSchema; threads?: number; libPath?: string },
    ): TalonNativeIndex<D, Id> {
      checkIndexOptions("buildAndOpen", opts, ["schema", "threads", "libPath"]);
      const schemaJson = opts?.schema ? JSON.stringify(opts.schema) : "";
      return TalonNativeIndex.openWith<D, Id>(
        opts?.libPath,
        `talon_build_and_open(${indexDir})`,
        (b) => b.buildAndOpen(jsonlPath, indexDir, schemaJson, opts?.threads ?? 0),
      );
    }

    static open<D extends object = DocInput, Id extends DocId = number>(
      indexDir: string,
      opts?: { libPath?: string },
    ): TalonNativeIndex<D, Id> {
      checkIndexOptions("open", opts, ["libPath"]);
      return TalonNativeIndex.openWith<D, Id>(opts?.libPath, `talon_open(${indexDir})`, (b) =>
        b.open(indexDir),
      );
    }

    static upgrade<D extends object = DocInput, Id extends DocId = number>(
      indexDir: string,
      opts?: { libPath?: string },
    ): TalonNativeIndex<D, Id> {
      checkIndexOptions("upgrade", opts, ["libPath"]);
      return TalonNativeIndex.openWith<D, Id>(opts?.libPath, `talon_upgrade(${indexDir})`, (b) =>
        b.upgrade(indexDir),
      );
    }

    static openReadOnlyLive<D extends object = DocInput, Id extends DocId = number>(
      indexDir: string,
      opts?: { libPath?: string },
    ): TalonNativeIndex<D, Id> {
      checkIndexOptions("openReadOnlyLive", opts, ["libPath"]);
      return TalonNativeIndex.openWith<D, Id>(
        opts?.libPath,
        `talon_open_read_only_live(${indexDir})`,
        (b) => b.openReadOnlyLive(indexDir),
      );
    }

    static searchIndexes<D extends object = DocInput, Id extends DocId = number>(
      indexes: Record<string, TalonNativeIndexBase<D, Id>>,
      query: string | QueryKind,
      opts: SimpleSearchOptions = {},
    ): IndexesSearchResponse<D, Id> {
      checkSearchOptions(opts);
      const search = typeof query === "string" ? { q: query } : { query };
      const command = { op: "search", ...search, ...opts };
      return this.execSeveral(indexes, command).search as IndexesSearchResponse<D, Id>;
    }

    static completeIndexes<D extends object = DocInput, Id extends DocId = number>(
      indexes: Record<string, TalonNativeIndexBase<D, Id>>,
      query: string,
      opts: CompleteOptions = {},
    ): string[] {
      checkCompleteOptions(opts);
      const command = { op: "complete", q: query, ...opts };
      return this.execSeveral(indexes, command).completions ?? [];
    }
  }

  return TalonNativeIndex;
}

import { existsSync } from "node:fs";
import path from "node:path";
import {
  assertDocId,
  captureSearchFilter,
  fieldWith,
  MAX_BATCH_DOCS,
  searchBody,
  snapshotOptions,
  syncFilter,
} from "./batch.ts";
import { readIndexConfig } from "./config.ts";
import { readIds } from "./ids.ts";
import { NO_ROOM, writeJson } from "./json-bytes.ts";
import {
  checkCompleteOptions,
  checkIdsOptions,
  checkIndexOptions,
  checkRequest,
  checkSearchOptions,
} from "./options.ts";
import type {
  AnyDoc,
  CompleteOptions,
  DocId,
  DocInput,
  DocOf,
  FieldList,
  IdOf,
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
  WriterHealth,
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
  writer_health?: WriterHealth;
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
const FLAG_HAS_CUSTOMER = 4;
const FLAG_TYPED_WORDS_OFF = 8;
const MAX_U32 = 0xffff_ffff;
/** High half of the first integer past `Number.MAX_SAFE_INTEGER`. */
const UNSAFE_HIGH = 0x20_0000;
/** What a search without JSON can say. */
const FAST_OPTIONS = new Set(["limit", "filter", "need_exact_total", "enable_proximity_boost"]);
/** Options that change nothing when they are false. */
const OFF_WHEN_FALSE = new Set([
  "highlight",
  "highlight_escape_html",
  "include_docs",
  "explain",
  "profile",
  "allow_typos",
  "suggest_spelling",
  "strict_syntax",
  "prefix_last_term",
  "include_private",
]);
const textEncoder = new TextEncoder();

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

/** Returns how many documents it found, or the answer that says why it did not search. */
export type FastSearchInvoker = (
  query: string,
  limit: number,
  flags: number,
  customer: number,
  filter: string | null,
) => number | string;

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

/**
 * The library that belongs to this module: that of the installed release or of the checkout that `dir`,
 * the folder of the module, is in. A bundler can put this code in a file of any program. The folders above
 * that one can belong to others, so only the names of the folders say where it is.
 */
export function ownLibrary(dir: string, file: string): string | undefined {
  const at = dir.replaceAll("\\", "/");
  let library: string;
  if (/\/talonsearch\/(current|releases\/[^/]+)\/sdk\/dist$/.test(at)) {
    library = path.resolve(dir, "../../lib", file);
  } else if (/\/packages\/talonsearch\/(src|dist)$/.test(at)) {
    library = path.resolve(dir, "../../../target/release", file);
  } else {
    return undefined;
  }
  return existsSync(library) ? library : undefined;
}

export function cstr(s: string): Uint8Array {
  if (s.includes("\0")) {
    throw new RangeError("C string argument must not contain embedded NUL bytes");
  }
  return Buffer.from(`${s}\0`, "utf8");
}

function assertPath(value: string, label: string): void {
  if (value.includes("\0")) {
    throw new RangeError(`${label} must not contain embedded NUL bytes`);
  }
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

const isU32 = (v: unknown): v is number =>
  typeof v === "number" && Number.isInteger(v) && v >= 0 && v <= MAX_U32;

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
export class TalonNativeIndexBase<
  D extends object = DocInput,
  Id extends DocId = number,
  L extends FieldList = FieldList,
> {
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
  /** A search without JSON returns numbers, so an index with text IDs always uses JSON. */
  private readonly hasTextIds: boolean;
  /** The field that holds the ID of a document. */
  private readonly idField: string;
  /** The field that keeps customers apart. */
  private readonly customer: string | undefined;

  constructor(backend: NativeBackend, handle: unknown) {
    this.backend = backend;
    this.handle = handle;
    this.fastSearch = backend.bindFastSearch(handle, this.fastIds, this.fastScores, this.fastTotal);
    const fields = this.exec({ op: "stats" }).schema?.fields ?? {};
    this.hasTextIds = fieldWith(fields, "text_id") !== undefined;
    this.idField = fieldWith(fields, "id", "text_id") ?? "id";
    this.customer = fieldWith(fields, "customer");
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
    call = "search",
  ): FfiResponse {
    const named = Object.entries(indexes);
    const [first] = named;
    if (!first || named.length > MAX_INDEXES) {
      const count = named.length;
      throw new RangeError(`a search takes 1 to ${MAX_INDEXES} indexes; this one names ${count}`);
    }
    const names = named.map(([name]) => name);
    const text = cstr(JSON.stringify({ ...searchBody(command, call), indexes: names }));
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

  private fastResponse(count: number | string): SearchResponse<D, Id> {
    if (typeof count === "string") {
      // This throws what it says.
      return readAnswer(count).search as SearchResponse<D, Id>;
    }
    const hits = new Array<SearchHit<D, Id>>(count);
    for (let i = 0; i < count; i++) {
      hits[i] = {
        id: joinHalves(this.fastIdHalves, i, "hit.id") as Id,
        score: this.fastScores[i] ?? 0,
      };
    }
    return { hits, total_hits: joinHalves(this.fastTotalHalves, 0, "total_hits") };
  }

  /** The answer without JSON, or nothing when this search needs it. */
  private searchFast(
    query: string,
    snap: Record<string, unknown>,
    captured: { filter: Record<string, unknown>; unset: string[] } | undefined,
  ): SearchResponse<D, Id> | undefined {
    if (this.hasTextIds) {
      return undefined;
    }
    for (const name in snap) {
      const v = snap[name];
      if (name === "typed_words_first" && v === false) {
        continue;
      }
      const isOff =
        v === undefined || (name === "offset" ? v === 0 : v === false && OFF_WHEN_FALSE.has(name));
      if (!isOff && !FAST_OPTIONS.has(name)) {
        return undefined;
      }
    }
    const {
      limit = 20,
      need_exact_total: exact = false,
      enable_proximity_boost: near = true,
    } = snap as SimpleSearchOptions<L>;
    if (!Number.isInteger(limit) || limit < 1 || limit > FAST_MAX_LIMIT) {
      return undefined;
    }
    if (typeof exact !== "boolean" || typeof near !== "boolean") {
      return undefined;
    }
    let flags =
      (exact ? FLAG_EXACT_TOTAL : 0) |
      (near ? FLAG_PROXIMITY_BOOST : 0) |
      (snap["typed_words_first"] === false ? FLAG_TYPED_WORDS_OFF : 0);
    let customer = 0;
    let filter: string | null = null;
    if (captured) {
      const filters = Object.entries(captured.filter);
      const [name, only] = filters[0] ?? [];
      if (captured.unset.length > 0) {
        // Only the JSON command can name fields whose values were left out.
        return this.exec({
          op: "search",
          q: query,
          ...snap,
          filter: captured.filter,
          unset_filters: captured.unset,
        }).search as SearchResponse<D, Id>;
      }
      if (filters.length === 1 && name === this.customer && isU32(only)) {
        customer = only;
        flags |= FLAG_HAS_CUSTOMER;
      } else if (filters.length > 0) {
        filter = JSON.stringify(captured.filter);
      }
    }
    // A `toJSON` of the caller can have closed the index.
    if (!this.fastSearch) {
      throw new Error("TalonNativeIndex handle is closed");
    }
    return this.fastResponse(this.fastSearch(query, limit, flags, customer, filter));
  }

  private runPreparedSearch(
    query: string,
    snap: Record<string, unknown>,
    captured: { filter: Record<string, unknown>; unset: string[] } | undefined,
  ): SearchResponse<D, Id> {
    if (!this.handle) {
      throw new Error("TalonNativeIndex handle is closed");
    }
    if (query.includes("\0")) {
      throw new RangeError("query must not contain NUL bytes");
    }
    const found = this.searchFast(query, snap, captured);
    if (found) {
      return found;
    }
    // `null` is the same as none.
    const body = Object.create(null) as Record<string, unknown>;
    body["op"] = "search";
    body["q"] = query;
    for (const [k, v] of Object.entries(snap)) {
      if (v !== null && k !== "signal" && k !== "filter") {
        body[k] = v;
      }
    }
    if (captured) {
      body["filter"] = captured.filter;
      if (captured.unset.length > 0) {
        body["unset_filters"] = captured.unset;
      }
    }
    return this.exec(body).search as SearchResponse<D, Id>;
  }

  search(query: string, opts: SimpleSearchOptions<L> = {}): SearchResponse<D, Id> {
    if (!this.handle) {
      throw new Error("TalonNativeIndex handle is closed");
    }
    if (query.includes("\0")) {
      throw new RangeError("query must not contain NUL bytes");
    }
    checkSearchOptions(opts);
    const snap = snapshotOptions(opts);
    const rawFilter = snap["filter"];
    const captured =
      rawFilter !== undefined && rawFilter !== null
        ? captureSearchFilter("search", rawFilter)
        : undefined;
    return this.runPreparedSearch(query, snap, captured);
  }

  searchStructured(request: SearchRequest<L>): SearchResponse<D, Id> {
    checkRequest(request);
    return this.exec({ op: "search", ...searchBody(request, "search") }).search as SearchResponse<
      D,
      Id
    >;
  }

  msearch(requests: MultiSearchItem<L>[]): { results: SearchResponse<D, Id>[] } {
    // Validate and capture every item before running any search, reading each filter once.
    const prepared = requests.map((item) => {
      checkRequest(item);
      const snap = snapshotOptions(item);
      const rawFilter = snap["filter"];
      const captured =
        rawFilter !== undefined && rawFilter !== null
          ? captureSearchFilter("search", rawFilter)
          : undefined;
      return { snap, captured };
    });
    const results = prepared.map(({ snap, captured }) => {
      if ("q" in snap && typeof snap["q"] === "string") {
        const { q, ...opts } = snap;
        return this.runPreparedSearch(q, opts, captured);
      }
      const body = Object.create(null) as Record<string, unknown>;
      body["op"] = "search";
      for (const [k, v] of Object.entries(snap)) {
        if (k !== "signal" && k !== "filter") {
          body[k] = v;
        }
      }
      if (captured) {
        body["filter"] = captured.filter;
        if (captured.unset.length > 0) {
          body["unset_filters"] = captured.unset;
        }
      }
      return this.exec(body).search as SearchResponse<D, Id>;
    });
    return { results };
  }

  /**
   * Finds the IDs of all documents that a search matches, for a database that filters, sorts and pages
   * them itself. Takes a search as text or a structured one. They are not ranked: numbers rise.
   */
  searchIds(query: string | IdsQuery, opts: IdsOptions<L> = {}): MatchingIds<Id> {
    checkIdsOptions(opts);
    const search = typeof query === "string" ? { q: query } : { query };
    const command = cstr(JSON.stringify({ ...search, ...searchBody(opts, "searchIds") }));
    // Last, because a `toJSON` of the caller can close the index.
    if (!this.handle) {
      throw new Error("TalonNativeIndex handle is closed");
    }
    return readIds<Id>(this.backend.searchIds(this.handle, command));
  }

  /**
   * Completes the last word of a search while someone types it: `annual le` to `annual leave`.
   * Returns whole searches, the best first.
   */
  complete(query: string, opts: CompleteOptions<L> = {}): string[] {
    checkCompleteOptions(opts);
    return (
      this.exec({ op: "complete", q: query, ...searchBody(opts, "complete") }).completions ?? []
    );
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
  sync(docs: Iterable<D>, opts: SyncOptions<L> = {}): SyncReport {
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
      ...(r.writer_health !== undefined ? { writer_health: r.writer_health } : {}),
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

/**
 * The static methods and constructor of `TalonNativeIndex`, the same for every entry point. Those that take
 * a `schema` know your documents and what a search can ask from its `fields`.
 */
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
  createEmpty<const L extends FieldList>(
    indexDir: string,
    opts: { schema: IndexSchema<L> & { fields: L }; libPath?: string },
  ): TalonNativeIndexBase<DocOf<L>, IdOf<L>, L>;
  createEmpty<D extends object = DocInput, Id extends DocId = number>(
    indexDir: string,
    opts?: { schema?: IndexSchema; libPath?: string },
  ): TalonNativeIndexBase<D, Id>;
  /** Open an existing index in read-write mode, or create a new empty one if absent. */
  openOrCreate<const L extends FieldList>(
    indexDir: string,
    opts: { schema: IndexSchema<L> & { fields: L }; libPath?: string },
  ): TalonNativeIndexBase<DocOf<L>, IdOf<L>, L>;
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
  buildAndOpen<const L extends FieldList>(
    jsonlPath: string,
    indexDir: string,
    opts: { schema: IndexSchema<L> & { fields: L }; threads?: number; libPath?: string },
  ): TalonNativeIndexBase<DocOf<L>, IdOf<L>, L>;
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
      assertPath(indexDir, "createEmpty: indexDir");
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
      assertPath(indexDir, "openOrCreate: indexDir");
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
      if (opts?.readOnly) {
        const requireCustomer = readRequireCustomerFilter(schema as Record<string, unknown>);
        const configuredCustomer = requireCustomer ? customerFieldName(schema.fields) : undefined;
        if (requireCustomer && !configuredCustomer) {
          throw new Error("`require_customer_filter` requires a `customer` field in `fields`");
        }
        const index = TalonNativeIndex.openReadOnlyLive<D, Id>(dir, { libPath });
        if (requireCustomer) {
          let stored: IndexSchema;
          try {
            stored = index.stats().schema;
          } catch (e) {
            index.close();
            throw e;
          }
          if (stored.require_customer_filter !== true) {
            index.close();
            throw new Error(
              `index '${dir}' was created without \`require_customer_filter\`; rebuild it to change it`,
            );
          }
          const storedCustomer = customerFieldName(stored.fields);
          if (storedCustomer !== configuredCustomer) {
            index.close();
            throw new Error(
              `index '${dir}' was created with customer field \`${storedCustomer ?? "none"}\`, not \`${configuredCustomer}\`; rebuild it to change it`,
            );
          }
        }
        return index;
      }
      return TalonNativeIndex.openOrCreate<D, Id>(dir, { schema, libPath });
    }

    static buildAndOpen<D extends object = DocInput, Id extends DocId = number>(
      jsonlPath: string,
      indexDir: string,
      opts?: { schema?: IndexSchema; threads?: number; libPath?: string },
    ): TalonNativeIndex<D, Id> {
      assertPath(jsonlPath, "buildAndOpen: jsonlPath");
      assertPath(indexDir, "buildAndOpen: indexDir");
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
      assertPath(indexDir, "open: indexDir");
      checkIndexOptions("open", opts, ["libPath"]);
      return TalonNativeIndex.openWith<D, Id>(opts?.libPath, `talon_open(${indexDir})`, (b) =>
        b.open(indexDir),
      );
    }

    static upgrade<D extends object = DocInput, Id extends DocId = number>(
      indexDir: string,
      opts?: { libPath?: string },
    ): TalonNativeIndex<D, Id> {
      assertPath(indexDir, "upgrade: indexDir");
      checkIndexOptions("upgrade", opts, ["libPath"]);
      return TalonNativeIndex.openWith<D, Id>(opts?.libPath, `talon_upgrade(${indexDir})`, (b) =>
        b.upgrade(indexDir),
      );
    }

    static openReadOnlyLive<D extends object = DocInput, Id extends DocId = number>(
      indexDir: string,
      opts?: { libPath?: string },
    ): TalonNativeIndex<D, Id> {
      assertPath(indexDir, "openReadOnlyLive: indexDir");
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
      const command = { op: "search", ...search, ...snapshotOptions(opts) };
      return this.execSeveral(indexes, command, "search").search as IndexesSearchResponse<D, Id>;
    }

    static completeIndexes<D extends object = DocInput, Id extends DocId = number>(
      indexes: Record<string, TalonNativeIndexBase<D, Id>>,
      query: string,
      opts: CompleteOptions = {},
    ): string[] {
      checkCompleteOptions(opts);
      const command = { op: "complete", q: query, ...snapshotOptions(opts) };
      return this.execSeveral(indexes, command, "complete").completions ?? [];
    }
  }

  return TalonNativeIndex;
}

function readRequireCustomerFilter(schema: Record<string, unknown>): boolean {
  if (!Object.hasOwn(schema, "require_customer_filter")) {
    return false;
  }
  const value = schema["require_customer_filter"];
  if (typeof value !== "boolean") {
    throw new TypeError(
      `\`require_customer_filter\` must be a boolean, got ${value === null ? "null" : typeof value}`,
    );
  }
  return value;
}

function customerFieldName(fields: unknown): string | undefined {
  if (typeof fields !== "object" || fields === null || Array.isArray(fields)) {
    return undefined;
  }
  let found: string | undefined;
  for (const [name, spec] of Object.entries(fields)) {
    const words =
      typeof spec === "string"
        ? spec
        : typeof spec === "object" &&
            spec !== null &&
            typeof (spec as { is?: unknown }).is === "string"
          ? (spec as { is: string }).is
          : undefined;
    if (words?.trim().split(/\s+/).includes("customer")) {
      if (found !== undefined) {
        throw new Error(`\`fields\` has two of \`customer\`: \`${found}\` and \`${name}\``);
      }
      found = name;
    }
  }
  return found;
}

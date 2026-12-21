import type {
  DocInput,
  IndexSchema,
  MultiSearchItem,
  NativeStatsResponse,
  SearchHit,
  SearchRequest,
  SearchResponse,
  SegmentMeta,
  SimpleSearchOptions,
} from "./types.ts";

interface FfiResponse {
  ok: boolean;
  search?: SearchResponse;
  results?: SearchResponse[];
  doc?: DocInput;
  docs?: (DocInput | null)[];
  schema?: IndexSchema;
  meta?: SegmentMeta;
  l0_docs?: number;
  segment_count?: number;
  count?: number;
  error?: string;
}

const FAST_MAX_LIMIT = 256;
const FLAG_EXACT_TOTAL = 1;
const FLAG_PROXIMITY_BOOST = 2;
const FLAG_HAS_TENANT = 4;
const FLAG_HAS_YEAR_MIN = 8;
const FLAG_HAS_YEAR_MAX = 16;
const MAX_U32 = 0xffff_ffff;
const ALLOWED_FILTER_KEYS = new Set([
  "tenant_id",
  "tenant_ids",
  "status",
  "statuses",
  "exclude_statuses",
  "category",
  "categories",
  "exclude_categories",
  "year_min",
  "year_max",
]);
const MAX_SAFE_BIGINT = BigInt(Number.MAX_SAFE_INTEGER);
const textEncoder = new TextEncoder();

function assertU32Filter(name: string, val: unknown): number {
  if (typeof val !== "number" || !Number.isInteger(val) || val < 0 || val > MAX_U32) {
    throw new RangeError(
      `filter.${name} must be an integer in [0, ${MAX_U32}], got ${String(val)}`,
    );
  }
  return val;
}

function validateFilterObject(filter: unknown): void {
  if (filter === undefined) {
    return;
  }
  if (!filter || typeof filter !== "object" || Array.isArray(filter)) {
    throw new TypeError("filter must be a plain object");
  }
  for (const key in filter) {
    if (!ALLOWED_FILTER_KEYS.has(key)) {
      throw new TypeError(`unknown filter key '${key}'`);
    }
  }
}

function assertSafeDocId(id: number): void {
  if (!Number.isSafeInteger(id) || id < 0) {
    throw new RangeError(
      `document id ${String(id)} must be a non-negative safe integer (<= ${Number.MAX_SAFE_INTEGER})`,
    );
  }
}

function safeBigIntToNumber(val: bigint, label: string): number {
  if (val > MAX_SAFE_BIGINT) {
    throw new RangeError(
      `${label} ${val.toString()} exceeds Number.MAX_SAFE_INTEGER (${Number.MAX_SAFE_INTEGER})`,
    );
  }
  return Number(val);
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
}

export interface NativeBackend {
  version(): string;
  buildInfo(): NativeBuildInfo;
  createEmpty(indexDir: string, schemaJson: string): unknown;
  openOrCreate(indexDir: string, schemaJson: string): unknown;
  buildAndOpen(jsonlPath: string, indexDir: string, schemaJson: string, threads: number): unknown;
  open(indexDir: string): unknown;
  openReadOnlyLive(indexDir: string): unknown;
  /** Prebinds handle + typed-array pointers once per instance so hot queries do zero WeakMap lookups. */
  bindFastSearch(
    handle: unknown,
    outIds: BigUint64Array,
    outScores: Float32Array,
    outTotal: BigUint64Array,
  ): FastSearchInvoker;
  execJson(handle: unknown, cmdJson: string): string | null;
  close(handle: unknown): void;
  lastError(): string | null;
}

export function nativeLibFilename(platform = process.platform): string {
  if (platform === "darwin") {
    return "libtalonsearch_ffi.dylib";
  }
  if (platform === "win32") {
    return "talonsearch_ffi.dll";
  }
  return "libtalonsearch_ffi.so";
}

export function cstr(s: string): Uint8Array {
  return Buffer.from(`${s}\0`, "utf8");
}

export function encodeCStringInto(input: string, scratch: Uint8Array): Uint8Array {
  const maxBytes = input.length * 3 + 1;
  const buf = maxBytes <= scratch.byteLength ? scratch : new Uint8Array(maxBytes);
  const { written } = textEncoder.encodeInto(input, buf);
  buf[written] = 0;
  return buf;
}

/**
 * Shared in-process native client core used by both the universal (`talonsearch/native` default)
 * and zero-dynamic-require Bun AOT (`talonsearch/native` `"bun"` condition) entry points.
 */
export class TalonNativeIndexBase {
  private readonly backend: NativeBackend;
  private handle: unknown;
  private readonly fastIds = new BigUint64Array(FAST_MAX_LIMIT);
  private readonly fastScores = new Float32Array(FAST_MAX_LIMIT);
  private readonly fastTotal = new BigUint64Array(1);
  private fastSearch: FastSearchInvoker | null;

  protected constructor(backend: NativeBackend, handle: unknown) {
    this.backend = backend;
    this.handle = handle;
    this.fastSearch = backend.bindFastSearch(handle, this.fastIds, this.fastScores, this.fastTotal);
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
    if (!this.handle) {
      throw new Error("TalonNativeIndex handle is closed");
    }
    const raw = this.backend.execJson(this.handle, JSON.stringify(payload));
    if (!raw) {
      throw new Error("talon_exec_json returned null");
    }
    const parsed = JSON.parse(raw) as FfiResponse;
    if (!parsed.ok) {
      throw new Error(parsed.error ?? "talonsearch native error");
    }
    return parsed;
  }

  search(query: string, opts?: SimpleSearchOptions): SearchResponse {
    if (!this.handle || !this.fastSearch) {
      throw new Error("TalonNativeIndex handle is closed");
    }
    if (query.includes("\0")) {
      throw new RangeError("query must not contain NUL bytes");
    }
    if (opts === undefined) {
      const count = this.fastSearch(query, 20, FLAG_PROXIMITY_BOOST, 0, 0, 0, null, null);
      const hits: SearchHit[] = new Array<SearchHit>(count);
      for (let i = 0; i < count; i++) {
        hits[i] = {
          id: safeBigIntToNumber(this.fastIds[i] ?? 0n, "hit.id"),
          score: this.fastScores[i] ?? 0,
        };
      }
      return { hits, total_hits: safeBigIntToNumber(this.fastTotal[0] ?? 0n, "total_hits") };
    }
    const rawLimit = opts.limit ?? 20;
    const limit = Number.isFinite(rawLimit) ? Math.max(1, Math.trunc(rawLimit)) : 20;
    const offset =
      opts.offset && Number.isFinite(opts.offset) ? Math.max(0, Math.trunc(opts.offset)) : 0;
    const f = opts.filter;
    const hasExtendedFilter =
      f !== undefined &&
      (f.tenant_ids !== undefined ||
        f.statuses !== undefined ||
        f.exclude_statuses !== undefined ||
        f.categories !== undefined ||
        f.exclude_categories !== undefined);
    if (
      !opts.need_facets &&
      !opts.highlight_body &&
      !opts.include_docs &&
      !opts.explain &&
      !opts.field_weights &&
      (!opts.sort_by || opts.sort_by === "relevance") &&
      (!opts.exclude_terms || opts.exclude_terms.length === 0) &&
      !opts.highlight_pre &&
      !opts.highlight_post &&
      opts.snippet_chars === undefined &&
      !hasExtendedFilter &&
      offset === 0 &&
      limit <= FAST_MAX_LIMIT
    ) {
      validateFilterObject(f);
      let flags = 0;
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
        tenantId = assertU32Filter("tenant_id", f.tenant_id);
        flags |= FLAG_HAS_TENANT;
      }
      if (f?.year_min !== undefined) {
        yearMin = assertU32Filter("year_min", f.year_min);
        flags |= FLAG_HAS_YEAR_MIN;
      }
      if (f?.year_max !== undefined) {
        yearMax = assertU32Filter("year_max", f.year_max);
        flags |= FLAG_HAS_YEAR_MAX;
      }
      if (f?.status !== undefined && typeof f.status !== "string") {
        throw new TypeError("filter.status must be a string");
      }
      if (f?.category !== undefined && typeof f.category !== "string") {
        throw new TypeError("filter.category must be a string");
      }
      if (f?.status?.includes("\0")) {
        throw new RangeError("filter.status must not contain NUL bytes");
      }
      if (f?.category?.includes("\0")) {
        throw new RangeError("filter.category must not contain NUL bytes");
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

      const hits: SearchHit[] = new Array<SearchHit>(count);
      for (let i = 0; i < count; i++) {
        hits[i] = {
          id: safeBigIntToNumber(this.fastIds[i] ?? 0n, "hit.id"),
          score: this.fastScores[i] ?? 0,
        };
      }
      return { hits, total_hits: safeBigIntToNumber(this.fastTotal[0] ?? 0n, "total_hits") };
    }

    const r = this.exec({
      op: "search_parsed",
      query,
      limit,
      offset,
      filter: opts.filter ?? {},
      ...(opts.exclude_terms ? { exclude_terms: opts.exclude_terms } : {}),
      ...(opts.field_weights ? { field_weights: opts.field_weights } : {}),
      ...(opts.sort_by ? { sort_by: opts.sort_by } : {}),
      need_exact_total: opts.need_exact_total ?? false,
      need_facets: opts.need_facets ?? false,
      enable_proximity_boost: opts.enable_proximity_boost ?? true,
      highlight_body: opts.highlight_body ?? false,
      include_docs: opts.include_docs ?? false,
      ...(opts.highlight_pre !== undefined ? { highlight_pre: opts.highlight_pre } : {}),
      ...(opts.highlight_post !== undefined ? { highlight_post: opts.highlight_post } : {}),
      ...(opts.snippet_chars !== undefined ? { snippet_chars: opts.snippet_chars } : {}),
      explain: opts.explain ?? false,
    });
    return r.search ?? { hits: [], total_hits: 0 };
  }

  searchStructured(request: SearchRequest): SearchResponse {
    const r = this.exec({ op: "search", request });
    return r.search ?? { hits: [], total_hits: 0 };
  }

  msearch(requests: MultiSearchItem[]): { results: SearchResponse[] } {
    const results = requests.map((item) => {
      if ("q" in item) {
        const { q, ...opts } = item;
        return this.search(q, opts);
      }
      return this.searchStructured(item);
    });
    return { results };
  }

  upsert(docs: DocInput | DocInput[]): number {
    if (Array.isArray(docs)) {
      return this.upsertBatch(docs);
    }
    assertSafeDocId(docs.id);
    return this.exec({ op: "upsert", doc: docs }).count ?? 1;
  }

  upsertBatch(docs: DocInput[]): number {
    for (const d of docs) {
      assertSafeDocId(d.id);
    }
    return this.exec({ op: "upsert_batch", docs }).count ?? 0;
  }

  /** Bulk-ingest a batch directly into an immutable sorted L1 segment (bypasses L0 WAL). */
  ingestSegment(docs: DocInput[], threads?: number): SegmentMeta {
    for (const d of docs) {
      assertSafeDocId(d.id);
    }
    const payload =
      threads !== undefined
        ? { op: "ingest_segment", docs, threads }
        : { op: "ingest_segment", docs };
    const r = this.exec(payload);
    if (!r.meta) {
      throw new Error("ingestSegment returned no metadata");
    }
    return r.meta;
  }

  getDoc(id: number): DocInput | null {
    assertSafeDocId(id);
    return this.exec({ op: "get_doc", id }).doc ?? null;
  }

  getDocs(ids: number[]): (DocInput | null)[] {
    for (const id of ids) {
      assertSafeDocId(id);
    }
    return this.exec({ op: "get_docs", ids }).docs ?? [];
  }

  delete(id: number): void {
    assertSafeDocId(id);
    this.exec({ op: "delete", id });
  }

  deleteBatch(ids: number[]): number {
    for (const id of ids) {
      assertSafeDocId(id);
    }
    return this.exec({ op: "delete_batch", ids }).count ?? 0;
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

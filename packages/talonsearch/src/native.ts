import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";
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

type FastSearchInvoker = (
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

interface NativeBackend {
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

interface NapiAddon {
  version(): string;
  buildInfo?: () => string;
  createEmpty(indexDir: string, schemaJson: string): unknown;
  openOrCreate(indexDir: string, schemaJson: string): unknown;
  buildAndOpen(jsonlPath: string, indexDir: string, schemaJson: string, threads: number): unknown;
  open(indexDir: string): unknown;
  openReadOnlyLive(indexDir: string): unknown;
  searchFast(
    handle: unknown,
    query: string,
    limit: number,
    flags: number,
    tenantId: number,
    yearMin: number,
    yearMax: number,
    status: string | null,
    category: string | null,
    outIds: BigUint64Array,
    outScores: Float32Array,
    outTotal: BigUint64Array,
  ): number;
  execJson(handle: unknown, cmdJson: string): string | null;
  close(handle: unknown): void;
  lastError(): string | null;
}

interface BunFfiModule {
  CString: new (ptr: unknown) => { toString(): string };
  FFIType: { ptr: unknown; cstring: unknown; u32: unknown; void: unknown };
  dlopen: (
    path: string,
    symbols: Record<string, { args: unknown[]; returns: unknown }>,
  ) => {
    symbols: {
      talon_version(): unknown;
      talon_build_info(): unknown;
      talon_last_error(): unknown;
      talon_create_empty(dir: unknown, schema: unknown): unknown;
      talon_open_or_create(dir: unknown, schema: unknown): unknown;
      talon_build_and_open(jsonl: unknown, dir: unknown, schema: unknown, threads: number): unknown;
      talon_open(dir: unknown): unknown;
      talon_open_read_only_live(dir: unknown): unknown;
      talon_search_fast(
        handle: unknown,
        query: unknown,
        limit: number,
        flags: number,
        tenantId: number,
        yearMin: number,
        yearMax: number,
        status: unknown,
        category: unknown,
        outIds: unknown,
        outScores: unknown,
        outTotal: unknown,
      ): number;
      talon_exec_json(handle: unknown, cmd: unknown): unknown;
      talon_free_str(ptr: unknown): void;
      talon_close(handle: unknown): void;
    };
  };
  ptr: (buf: ArrayBufferView) => unknown;
}

const backendCache = new Map<string, NativeBackend>();

function nativeLibFilename(platform = process.platform): string {
  if (platform === "darwin") {
    return "libtalonsearch_ffi.dylib";
  }
  if (platform === "win32") {
    return "talonsearch_ffi.dll";
  }
  return "libtalonsearch_ffi.so";
}

function moduleDir(): string {
  return path.dirname(fileURLToPath(import.meta.url));
}

/**
 * Resolves the native `talonsearch_ffi` shared library in order:
 * 1. Explicit `libPath` argument
 * 2. `TALONSEARCH_LIB_PATH` environment variable
 * 3. Versioned release sibling (`../../lib/<file>` alongside an installed `sdk/dist/` release)
 * 4. Precompiled `@talonsearch/<platform>-<arch>` optionalDependency
 * 5. Local workspace build (`target/release/libtalonsearch_ffi.{so,dylib,dll}`)
 * 6. User-installed current release (`~/.local/share/talonsearch/current/lib/<file>` / `~/.local/lib/<file>`)
 */
export function resolveNativeLibraryPath(explicitPath?: string): string {
  if (explicitPath) {
    return explicitPath;
  }
  const envPath = process.env["TALONSEARCH_LIB_PATH"];
  if (envPath && fs.existsSync(envPath)) {
    return envPath;
  }

  const file = nativeLibFilename();
  const dir = moduleDir();
  const releaseSibling = path.resolve(dir, "../../lib", file);
  if (fs.existsSync(releaseSibling) && fs.existsSync(path.resolve(dir, "../../build-info.json"))) {
    return releaseSibling;
  }

  const pkgName = `@talonsearch/${process.platform}-${process.arch}`;
  try {
    const req = createRequire(import.meta.url);
    const candidate = req.resolve(`${pkgName}/${file}`);
    if (fs.existsSync(candidate)) {
      return candidate;
    }
  } catch {
    // Optional platform package not installed; fall through to local workspace / installed release.
  }

  const localRelease = path.resolve(dir, "../../../target/release", file);
  if (fs.existsSync(localRelease)) {
    return localRelease;
  }
  const home = process.env["HOME"];
  if (home) {
    const currentInstalled = path.join(
      home,
      ".local",
      "share",
      "talonsearch",
      "current",
      "lib",
      file,
    );
    if (fs.existsSync(currentInstalled)) {
      return currentInstalled;
    }
    const userInstalled = path.join(home, ".local", "lib", file);
    if (fs.existsSync(userInstalled)) {
      return userInstalled;
    }
  }
  throw new Error(
    `Could not locate TalonSearch native library (${file}). Install ${pkgName}, set TALONSEARCH_LIB_PATH, or run \`cargo build --release -p talonsearch-ffi\`.`,
  );
}

function cstr(s: string): Uint8Array {
  return Buffer.from(`${s}\0`, "utf8");
}

function encodeCStringInto(input: string, scratch: Uint8Array): Uint8Array {
  const maxBytes = input.length * 3 + 1;
  const buf = maxBytes <= scratch.byteLength ? scratch : new Uint8Array(maxBytes);
  const { written } = textEncoder.encodeInto(input, buf);
  buf[written] = 0;
  return buf;
}

function loadBunBackend(resolvedPath: string): NativeBackend {
  const req = createRequire(import.meta.url);
  const ffi = req("bun:ffi") as BunFfiModule;
  const { CString, FFIType, dlopen, ptr } = ffi;
  const lib = dlopen(resolvedPath, {
    talon_version: { args: [], returns: FFIType.ptr },
    talon_build_info: { args: [], returns: FFIType.ptr },
    talon_last_error: { args: [], returns: FFIType.ptr },
    talon_create_empty: { args: [FFIType.cstring, FFIType.cstring], returns: FFIType.ptr },
    talon_open_or_create: { args: [FFIType.cstring, FFIType.cstring], returns: FFIType.ptr },
    talon_build_and_open: {
      args: [FFIType.cstring, FFIType.cstring, FFIType.cstring, FFIType.u32],
      returns: FFIType.ptr,
    },
    talon_open: { args: [FFIType.cstring], returns: FFIType.ptr },
    talon_open_read_only_live: { args: [FFIType.cstring], returns: FFIType.ptr },
    talon_search_fast: {
      args: [
        FFIType.ptr,
        FFIType.cstring,
        FFIType.u32,
        FFIType.u32,
        FFIType.u32,
        FFIType.u32,
        FFIType.u32,
        FFIType.ptr,
        FFIType.ptr,
        FFIType.ptr,
        FFIType.ptr,
        FFIType.ptr,
      ],
      returns: FFIType.u32,
    },
    talon_exec_json: { args: [FFIType.ptr, FFIType.cstring], returns: FFIType.ptr },
    talon_free_str: { args: [FFIType.ptr], returns: FFIType.void },
    talon_close: { args: [FFIType.ptr], returns: FFIType.void },
  });

  const syms = lib.symbols;

  return {
    version() {
      const p = syms.talon_version();
      return p ? new CString(p).toString() : "unknown";
    },
    buildInfo() {
      const p = syms.talon_build_info();
      if (p) {
        return JSON.parse(new CString(p).toString()) as NativeBuildInfo;
      }
      const v = this.version();
      const [ver = "unknown", sha = "unknown"] = v.split("+");
      return { version: ver, git_sha: sha, build_version: v };
    },
    createEmpty(indexDir, schemaJson) {
      const d = cstr(indexDir);
      const s = cstr(schemaJson);
      return syms.talon_create_empty(ptr(d), ptr(s));
    },
    openOrCreate(indexDir, schemaJson) {
      const d = cstr(indexDir);
      const s = cstr(schemaJson);
      return syms.talon_open_or_create(ptr(d), ptr(s));
    },
    buildAndOpen(jsonlPath, indexDir, schemaJson, threads) {
      const j = cstr(jsonlPath);
      const d = cstr(indexDir);
      const s = cstr(schemaJson);
      return syms.talon_build_and_open(ptr(j), ptr(d), ptr(s), threads);
    },
    open(indexDir) {
      const d = cstr(indexDir);
      return syms.talon_open(ptr(d));
    },
    openReadOnlyLive(indexDir) {
      const d = cstr(indexDir);
      return syms.talon_open_read_only_live(ptr(d));
    },
    bindFastSearch(handle, outIds, outScores, outTotal) {
      const idsPtr = ptr(outIds);
      const scoresPtr = ptr(outScores);
      const totalPtr = ptr(outTotal);
      const queryScratch = new Uint8Array(512);
      const statusScratch = new Uint8Array(128);
      const categoryScratch = new Uint8Array(128);
      const queryScratchPtr = ptr(queryScratch);
      const statusScratchPtr = ptr(statusScratch);
      const categoryScratchPtr = ptr(categoryScratch);
      return (query, limit, flags, tenantId, yearMin, yearMax, status, category) => {
        const qBuf = encodeCStringInto(query, queryScratch);
        const qPtr = qBuf === queryScratch ? queryScratchPtr : ptr(qBuf);
        let stPtr: unknown = null;
        if (status !== null) {
          const stBuf = encodeCStringInto(status, statusScratch);
          stPtr = stBuf === statusScratch ? statusScratchPtr : ptr(stBuf);
        }
        let catPtr: unknown = null;
        if (category !== null) {
          const catBuf = encodeCStringInto(category, categoryScratch);
          catPtr = catBuf === categoryScratch ? categoryScratchPtr : ptr(catBuf);
        }
        return syms.talon_search_fast(
          handle,
          qPtr,
          limit,
          flags,
          tenantId,
          yearMin,
          yearMax,
          stPtr,
          catPtr,
          idsPtr,
          scoresPtr,
          totalPtr,
        );
      };
    },
    execJson(handle, cmdJson) {
      const pBuf = cstr(cmdJson);
      const resPtr = syms.talon_exec_json(handle, ptr(pBuf));
      if (!resPtr) {
        return null;
      }
      const raw = new CString(resPtr).toString();
      syms.talon_free_str(resPtr);
      return raw;
    },
    close(handle) {
      syms.talon_close(handle);
    },
    lastError() {
      const errPtr = syms.talon_last_error();
      return errPtr ? new CString(errPtr).toString() : null;
    },
  };
}

function loadNapiBackend(resolvedPath: string): NativeBackend {
  const mod = { exports: {} as NapiAddon };
  (process as unknown as { dlopen(m: { exports: unknown }, filename: string): void }).dlopen(
    mod,
    resolvedPath,
  );
  const addon = mod.exports;
  if (typeof addon.open !== "function" || typeof addon.searchFast !== "function") {
    throw new Error(
      `Loaded ${resolvedPath} via Node-API but expected TalonSearch exports were missing`,
    );
  }
  return {
    version: () => (typeof addon.version === "function" ? addon.version() : "unknown"),
    buildInfo: () => {
      if (typeof addon.buildInfo === "function") {
        return JSON.parse(addon.buildInfo()) as NativeBuildInfo;
      }
      const v = typeof addon.version === "function" ? addon.version() : "unknown";
      const [ver = "unknown", sha = "unknown"] = v.split("+");
      return { version: ver, git_sha: sha, build_version: v };
    },
    createEmpty: (indexDir, schemaJson) => addon.createEmpty(indexDir, schemaJson) ?? null,
    openOrCreate: (indexDir, schemaJson) => addon.openOrCreate(indexDir, schemaJson) ?? null,
    buildAndOpen: (jsonlPath, indexDir, schemaJson, threads) =>
      addon.buildAndOpen(jsonlPath, indexDir, schemaJson, threads) ?? null,
    open: (indexDir) => addon.open(indexDir) ?? null,
    openReadOnlyLive: (indexDir) => addon.openReadOnlyLive(indexDir) ?? null,
    bindFastSearch:
      (handle, outIds, outScores, outTotal) =>
      (query, limit, flags, tenantId, yearMin, yearMax, status, category) =>
        addon.searchFast(
          handle,
          query,
          limit,
          flags,
          tenantId,
          yearMin,
          yearMax,
          status,
          category,
          outIds,
          outScores,
          outTotal,
        ),
    execJson: (handle, cmdJson) => addon.execJson(handle, cmdJson),
    close: (handle) => addon.close(handle),
    lastError: () => addon.lastError(),
  };
}

function loadBackend(libPath?: string): NativeBackend {
  const resolved = resolveNativeLibraryPath(libPath);
  let cached = backendCache.get(resolved);
  if (!cached) {
    const isBun = typeof (globalThis as { Bun?: unknown }).Bun !== "undefined";
    cached = isBun ? loadBunBackend(resolved) : loadNapiBackend(resolved);
    backendCache.set(resolved, cached);
  }
  return cached;
}

/**
 * Ultra-low-latency in-process native client for TalonSearch (works on BOTH Bun via `bun:ffi`
 * and Node.js via zero-dependency Node-API `process.dlopen`).
 *
 * Uses a zero-JSON binary fast path (`talon_search_fast`) for standard queries (`limit <= 256`,
 * `offset == 0`, no facets/snippets/docs) and supports both single-writer read-write mode and
 * hybrid `openReadOnlyLive` shared-memory mode (`state.shm`).
 */
export class TalonNativeIndex {
  private readonly backend: NativeBackend;
  private handle: unknown;
  private readonly fastIds = new BigUint64Array(FAST_MAX_LIMIT);
  private readonly fastScores = new Float32Array(FAST_MAX_LIMIT);
  private readonly fastTotal = new BigUint64Array(1);
  private fastSearch: FastSearchInvoker | null;

  private constructor(backend: NativeBackend, handle: unknown) {
    this.backend = backend;
    this.handle = handle;
    this.fastSearch = backend.bindFastSearch(handle, this.fastIds, this.fastScores, this.fastTotal);
  }

  private static openWith(
    libPath: string | undefined,
    label: string,
    fn: (b: NativeBackend) => unknown,
  ): TalonNativeIndex {
    const backend = loadBackend(libPath);
    const h = fn(backend);
    if (!h) {
      const detail = backend.lastError();
      throw new Error(`${label} failed${detail ? `: ${detail}` : ""}`);
    }
    return new TalonNativeIndex(backend, h);
  }

  /** Return the embedded native library build version (`"<semver>+<git_sha>"`). */
  static version(libPath?: string): string {
    return loadBackend(libPath).version();
  }

  /** Return structured native library build provenance (`{ version, git_sha, build_version }`). */
  static buildInfo(libPath?: string): NativeBuildInfo {
    return loadBackend(libPath).buildInfo();
  }

  /** Create a brand-new empty index (throws if `indexDir` already contains an index). */
  static createEmpty(
    indexDir: string,
    opts?: { schema?: IndexSchema; libPath?: string },
  ): TalonNativeIndex {
    const schemaJson = opts?.schema ? JSON.stringify(opts.schema) : "";
    return TalonNativeIndex.openWith(opts?.libPath, `talon_create_empty(${indexDir})`, (b) =>
      b.createEmpty(indexDir, schemaJson),
    );
  }

  /** Open an existing index in read-write mode, or create a new empty one if absent. */
  static openOrCreate(
    indexDir: string,
    opts?: { schema?: IndexSchema; libPath?: string },
  ): TalonNativeIndex {
    const schemaJson = opts?.schema ? JSON.stringify(opts.schema) : "";
    return TalonNativeIndex.openWith(opts?.libPath, `talon_open_or_create(${indexDir})`, (b) =>
      b.openOrCreate(indexDir, schemaJson),
    );
  }

  static buildAndOpen(
    jsonlPath: string,
    indexDir: string,
    opts?: { schema?: IndexSchema; threads?: number; libPath?: string },
  ): TalonNativeIndex {
    const schemaJson = opts?.schema ? JSON.stringify(opts.schema) : "";
    return TalonNativeIndex.openWith(opts?.libPath, `talon_build_and_open(${indexDir})`, (b) =>
      b.buildAndOpen(jsonlPath, indexDir, schemaJson, opts?.threads ?? 0),
    );
  }

  static open(indexDir: string, opts?: { libPath?: string }): TalonNativeIndex {
    return TalonNativeIndex.openWith(opts?.libPath, `talon_open(${indexDir})`, (b) =>
      b.open(indexDir),
    );
  }

  /**
   * Open a writer's index directory in zero-IPC `read_only_live` mode.
   * Automatically reflects live L0 WAL writes, flushes, and L1 compactions via `state.shm`.
   */
  static openReadOnlyLive(indexDir: string, opts?: { libPath?: string }): TalonNativeIndex {
    return TalonNativeIndex.openWith(opts?.libPath, `talon_open_read_only_live(${indexDir})`, (b) =>
      b.openReadOnlyLive(indexDir),
    );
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

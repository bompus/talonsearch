import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";
import type {
  DocInput,
  IndexSchema,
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
  doc?: DocInput;
  schema?: IndexSchema;
  meta?: SegmentMeta;
  l0_docs?: number;
  segment_count?: number;
  count?: number;
  error?: string;
}

const FAST_MAX_LIMIT = 256;
const textEncoder = new TextEncoder();

interface NativeBackend {
  createEmpty(indexDir: string, schemaJson: string): unknown;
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
    queryScratch: Uint8Array,
    statusScratch: Uint8Array,
    categoryScratch: Uint8Array,
  ): number;
  execJson(handle: unknown, cmdJson: string): string | null;
  close(handle: unknown): void;
  lastError(): string | null;
}

interface NapiAddon {
  createEmpty(indexDir: string, schemaJson: string): bigint;
  buildAndOpen(jsonlPath: string, indexDir: string, schemaJson: string, threads: number): bigint;
  open(indexDir: string): bigint;
  openReadOnlyLive(indexDir: string): bigint;
  searchFast(
    handle: bigint,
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
  execJson(handle: bigint, cmdJson: string): string | null;
  close(handle: bigint): void;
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
      talon_last_error(): unknown;
      talon_create_empty(dir: unknown, schema: unknown): unknown;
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
 * 3. Precompiled `@talonsearch/<platform>-<arch>` optionalDependency
 * 4. Local workspace build (`target/release/libtalonsearch_ffi.{so,dylib,dll}`)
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
  const pkgName = `@talonsearch/${process.platform}-${process.arch}`;
  try {
    const req = createRequire(import.meta.url);
    const candidate = req.resolve(`${pkgName}/${file}`);
    if (fs.existsSync(candidate)) {
      return candidate;
    }
  } catch {
    // Optional platform package not installed; fall through to local workspace build.
  }

  const localRelease = path.resolve(moduleDir(), "../../../target/release", file);
  if (fs.existsSync(localRelease)) {
    return localRelease;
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
    talon_last_error: { args: [], returns: FFIType.ptr },
    talon_create_empty: { args: [FFIType.cstring, FFIType.cstring], returns: FFIType.ptr },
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

  const ptrCache = new WeakMap<ArrayBufferView, unknown>();
  const getPtr = (buf: ArrayBufferView): unknown => {
    let p = ptrCache.get(buf);
    if (p === undefined) {
      p = ptr(buf);
      ptrCache.set(buf, p);
    }
    return p;
  };

  return {
    createEmpty(indexDir, schemaJson) {
      const d = cstr(indexDir);
      const s = cstr(schemaJson);
      return lib.symbols.talon_create_empty(ptr(d), ptr(s));
    },
    buildAndOpen(jsonlPath, indexDir, schemaJson, threads) {
      const j = cstr(jsonlPath);
      const d = cstr(indexDir);
      const s = cstr(schemaJson);
      return lib.symbols.talon_build_and_open(ptr(j), ptr(d), ptr(s), threads);
    },
    open(indexDir) {
      const d = cstr(indexDir);
      return lib.symbols.talon_open(ptr(d));
    },
    openReadOnlyLive(indexDir) {
      const d = cstr(indexDir);
      return lib.symbols.talon_open_read_only_live(ptr(d));
    },
    searchFast(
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
      queryScratch,
      statusScratch,
      categoryScratch,
    ) {
      const qBuf = encodeCStringInto(query, queryScratch);
      const stBuf = status ? encodeCStringInto(status, statusScratch) : null;
      const catBuf = category ? encodeCStringInto(category, categoryScratch) : null;
      return lib.symbols.talon_search_fast(
        handle,
        ptr(qBuf),
        limit,
        flags,
        tenantId,
        yearMin,
        yearMax,
        stBuf ? ptr(stBuf) : null,
        catBuf ? ptr(catBuf) : null,
        getPtr(outIds),
        getPtr(outScores),
        getPtr(outTotal),
      );
    },
    execJson(handle, cmdJson) {
      const pBuf = cstr(cmdJson);
      const resPtr = lib.symbols.talon_exec_json(handle, ptr(pBuf));
      if (!resPtr) {
        return null;
      }
      const raw = new CString(resPtr).toString();
      lib.symbols.talon_free_str(resPtr);
      return raw;
    },
    close(handle) {
      lib.symbols.talon_close(handle);
    },
    lastError() {
      const errPtr = lib.symbols.talon_last_error();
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
    createEmpty: (indexDir, schemaJson) => {
      const h = addon.createEmpty(indexDir, schemaJson);
      return h === 0n ? null : h;
    },
    buildAndOpen: (jsonlPath, indexDir, schemaJson, threads) => {
      const h = addon.buildAndOpen(jsonlPath, indexDir, schemaJson, threads);
      return h === 0n ? null : h;
    },
    open: (indexDir) => {
      const h = addon.open(indexDir);
      return h === 0n ? null : h;
    },
    openReadOnlyLive: (indexDir) => {
      const h = addon.openReadOnlyLive(indexDir);
      return h === 0n ? null : h;
    },
    searchFast: (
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
    ) =>
      addon.searchFast(
        handle as bigint,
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
    execJson: (handle, cmdJson) => addon.execJson(handle as bigint, cmdJson),
    close: (handle) => addon.close(handle as bigint),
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
 * Uses a zero-JSON binary fast path (`talon_search_fast`) for standard queries and supports both
 * standalone read-write mode and hybrid `openReadOnlyLive` shared-memory mode (`state.shm`).
 */
export class TalonNativeIndex {
  private readonly backend: NativeBackend;
  private handle: unknown;
  private readonly fastIds = new BigUint64Array(FAST_MAX_LIMIT);
  private readonly fastScores = new Float32Array(FAST_MAX_LIMIT);
  private readonly fastTotal = new BigUint64Array(1);
  private readonly queryScratch = new Uint8Array(512);
  private readonly statusScratch = new Uint8Array(128);
  private readonly categoryScratch = new Uint8Array(128);

  private constructor(backend: NativeBackend, handle: unknown) {
    this.backend = backend;
    this.handle = handle;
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

  static createEmpty(
    indexDir: string,
    opts?: { schema?: IndexSchema; libPath?: string },
  ): TalonNativeIndex {
    const schemaJson = opts?.schema ? JSON.stringify(opts.schema) : "";
    return TalonNativeIndex.openWith(opts?.libPath, `talon_create_empty(${indexDir})`, (b) =>
      b.createEmpty(indexDir, schemaJson),
    );
  }

  static buildAndOpen(
    jsonlPath: string,
    indexDir: string,
    opts?: { schema?: IndexSchema; threads?: number; libPath?: string },
  ): TalonNativeIndex {
    const schemaJson = opts?.schema ? JSON.stringify(opts.schema) : "";
    return TalonNativeIndex.openWith(opts?.libPath, `talon_build_and_open(${indexDir})`, (b) =>
      b.buildAndOpen(jsonlPath, indexDir, schemaJson, opts?.threads ?? 4),
    );
  }

  static open(indexDir: string, opts?: { libPath?: string }): TalonNativeIndex {
    return TalonNativeIndex.openWith(opts?.libPath, `talon_open(${indexDir})`, (b) =>
      b.open(indexDir),
    );
  }

  /**
   * Open a writer's index directory in zero-IPC `read_only_live` mode.
   * Automatically reflects live L0 WAL writes, flushes, and L1 compactions via `state.shm` (~1 ns check).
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
    const rawLimit = opts?.limit ?? 20;
    const limit = Number.isFinite(rawLimit) ? Math.max(1, Math.trunc(rawLimit)) : 20;
    if (!opts?.need_facets && !opts?.highlight_body && limit <= FAST_MAX_LIMIT && this.handle) {
      const f = opts?.filter;
      let flags = 0;
      if (opts?.need_exact_total) {
        flags |= 1;
      }
      if (opts?.enable_proximity_boost ?? true) {
        flags |= 2;
      }
      if (f?.tenant_id !== undefined) {
        flags |= 4;
      }
      if (f?.year_min !== undefined) {
        flags |= 8;
      }
      if (f?.year_max !== undefined) {
        flags |= 16;
      }

      const count = this.backend.searchFast(
        this.handle,
        query,
        limit,
        flags,
        f?.tenant_id ?? 0,
        f?.year_min ?? 0,
        f?.year_max ?? 0,
        f?.status ?? null,
        f?.category ?? null,
        this.fastIds,
        this.fastScores,
        this.fastTotal,
        this.queryScratch,
        this.statusScratch,
        this.categoryScratch,
      );

      const hits: SearchHit[] = [];
      for (let i = 0; i < count; i++) {
        hits.push({
          id: Number(this.fastIds[i]),
          score: this.fastScores[i] ?? 0,
        });
      }
      return { hits, total_hits: Number(this.fastTotal[0]) };
    }

    const r = this.exec({
      op: "search_parsed",
      query,
      limit,
      filter: opts?.filter ?? {},
      need_exact_total: opts?.need_exact_total ?? false,
      need_facets: opts?.need_facets ?? false,
      enable_proximity_boost: opts?.enable_proximity_boost ?? true,
      highlight_body: opts?.highlight_body ?? false,
    });
    return r.search ?? { hits: [], total_hits: 0 };
  }

  searchStructured(request: SearchRequest): SearchResponse {
    const r = this.exec({ op: "search", request });
    return r.search ?? { hits: [], total_hits: 0 };
  }

  upsert(docs: DocInput | DocInput[]): number {
    if (Array.isArray(docs)) {
      return this.upsertBatch(docs);
    }
    return this.exec({ op: "upsert", doc: docs }).count ?? 1;
  }

  upsertBatch(docs: DocInput[]): number {
    return this.exec({ op: "upsert_batch", docs }).count ?? 0;
  }

  getDoc(id: number): DocInput | null {
    return this.exec({ op: "get_doc", id }).doc ?? null;
  }

  delete(id: number): void {
    this.exec({ op: "delete", id });
  }

  flush(threads = 4): SegmentMeta {
    const r = this.exec({ op: "flush_l0", threads });
    if (!r.meta) {
      throw new Error("flush returned no metadata");
    }
    return r.meta;
  }

  compact(threads = 4): SegmentMeta {
    const r = this.exec({ op: "compact", threads });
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
    }
  }

  [Symbol.dispose](): void {
    this.close();
  }
}

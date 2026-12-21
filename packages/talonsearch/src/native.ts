import { CString, FFIType, dlopen, ptr, type Pointer } from "bun:ffi";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import type {
  DocInput,
  IndexSchema,
  SearchHit,
  SearchRequest,
  SearchResponse,
  SegmentMeta,
  SimpleSearchOptions,
} from "./types.ts";

interface FfiResponse {
  ok: boolean;
  search?: SearchResponse;
  meta?: SegmentMeta;
  count?: number;
  error?: string;
}

const FFI_SPEC = {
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
} as const;

type TalonLib = ReturnType<typeof dlopen<typeof FFI_SPEC>>;
const libCache = new Map<string, TalonLib>();
const FAST_MAX_LIMIT = 256;

function nativeLibFilename(platform = process.platform): string {
  if (platform === "darwin") {
    return "libtalonsearch_ffi.dylib";
  }
  if (platform === "win32") {
    return "talonsearch_ffi.dll";
  }
  return "libtalonsearch_ffi.so";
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
    const resolved = import.meta.resolve(`${pkgName}/${file}`);
    const candidate = resolved.startsWith("file://") ? fileURLToPath(resolved) : resolved;
    if (fs.existsSync(candidate)) {
      return candidate;
    }
  } catch {
    // Optional platform package not installed; fall through to local workspace build.
  }

  const localRelease = path.resolve(import.meta.dir, "../../../target/release", file);
  if (fs.existsSync(localRelease)) {
    return localRelease;
  }
  throw new Error(
    `Could not locate TalonSearch native library (${file}). Install ${pkgName}, set TALONSEARCH_LIB_PATH, or run \`cargo build --release -p talonsearch-ffi\`.`,
  );
}

function loadLib(libPath?: string): TalonLib {
  const resolved = resolveNativeLibraryPath(libPath);
  let cached = libCache.get(resolved);
  if (!cached) {
    cached = dlopen(resolved, FFI_SPEC);
    libCache.set(resolved, cached);
  }
  return cached;
}

function cstr(s: string): Buffer {
  return Buffer.from(`${s}\0`, "utf8");
}

function openHandle(
  libPath: string | undefined,
  label: string,
  fn: (lib: TalonLib) => Pointer | bigint | null,
): TalonNativeIndex {
  const lib = loadLib(libPath);
  const h = fn(lib);
  if (!h) {
    const errPtr = lib.symbols.talon_last_error();
    const detail = errPtr ? `: ${new CString(errPtr).toString()}` : "";
    throw new Error(`${label} failed${detail}`);
  }
  return new TalonNativeIndex(lib, h);
}

const textEncoder = new TextEncoder();

function encodeCStringInto(input: string, scratch: Uint8Array): Uint8Array {
  const maxBytes = input.length * 3 + 1;
  const buf = maxBytes <= scratch.byteLength ? scratch : new Uint8Array(maxBytes);
  const { written } = textEncoder.encodeInto(input, buf);
  buf[written] = 0;
  return buf;
}

/**
 * Ultra-low-latency in-process `bun:ffi` client for TalonSearch (Bun only).
 * Uses a zero-JSON binary fast path (`talon_search_fast`) for standard queries and supports
 * both standalone read-write mode and hybrid `openReadOnlyLive` shared-memory mode (`state.shm`).
 */
export class TalonNativeIndex {
  private readonly lib: TalonLib;
  private handle: Pointer | bigint | null;
  private readonly fastIds = new BigUint64Array(FAST_MAX_LIMIT);
  private readonly fastScores = new Float32Array(FAST_MAX_LIMIT);
  private readonly fastTotal = new BigUint64Array(1);
  private readonly fastIdsPtr: Pointer;
  private readonly fastScoresPtr: Pointer;
  private readonly fastTotalPtr: Pointer;
  private readonly queryScratch = new Uint8Array(512);
  private readonly statusScratch = new Uint8Array(128);
  private readonly categoryScratch = new Uint8Array(128);

  constructor(lib: TalonLib, handle: Pointer | bigint) {
    this.lib = lib;
    this.handle = handle;
    this.fastIdsPtr = ptr(this.fastIds);
    this.fastScoresPtr = ptr(this.fastScores);
    this.fastTotalPtr = ptr(this.fastTotal);
  }

  static createEmpty(
    indexDir: string,
    opts?: { schema?: IndexSchema; libPath?: string },
  ): TalonNativeIndex {
    const dBuf = cstr(indexDir);
    const sBuf = cstr(opts?.schema ? JSON.stringify(opts.schema) : "");
    return openHandle(opts?.libPath, `talon_create_empty(${indexDir})`, (lib) =>
      lib.symbols.talon_create_empty(ptr(dBuf), ptr(sBuf)),
    );
  }

  static buildAndOpen(
    jsonlPath: string,
    indexDir: string,
    opts?: { schema?: IndexSchema; threads?: number; libPath?: string },
  ): TalonNativeIndex {
    const jBuf = cstr(jsonlPath);
    const dBuf = cstr(indexDir);
    const sBuf = cstr(opts?.schema ? JSON.stringify(opts.schema) : "");
    return openHandle(opts?.libPath, `talon_build_and_open(${indexDir})`, (lib) =>
      lib.symbols.talon_build_and_open(ptr(jBuf), ptr(dBuf), ptr(sBuf), opts?.threads ?? 4),
    );
  }

  static open(indexDir: string, opts?: { libPath?: string }): TalonNativeIndex {
    const dBuf = cstr(indexDir);
    return openHandle(opts?.libPath, `talon_open(${indexDir})`, (lib) =>
      lib.symbols.talon_open(ptr(dBuf)),
    );
  }

  /**
   * Open a writer's index directory in zero-IPC `read_only_live` mode.
   * Automatically reflects live L0 WAL writes and L1 compactions via `state.shm` (~1 ns check).
   */
  static openReadOnlyLive(indexDir: string, opts?: { libPath?: string }): TalonNativeIndex {
    const dBuf = cstr(indexDir);
    return openHandle(opts?.libPath, `talon_open_read_only_live(${indexDir})`, (lib) =>
      lib.symbols.talon_open_read_only_live(ptr(dBuf)),
    );
  }

  private exec(payload: unknown): FfiResponse {
    if (!this.handle) {
      throw new Error("TalonNativeIndex handle is closed");
    }
    const pBuf = cstr(JSON.stringify(payload));
    const resPtr = this.lib.symbols.talon_exec_json(this.handle, ptr(pBuf));
    if (!resPtr) {
      throw new Error("talon_exec_json returned null");
    }
    const raw = new CString(resPtr).toString();
    this.lib.symbols.talon_free_str(resPtr);
    const parsed = JSON.parse(raw) as FfiResponse;
    if (!parsed.ok) {
      throw new Error(parsed.error ?? "talonsearch native error");
    }
    return parsed;
  }

  search(query: string, opts?: SimpleSearchOptions): SearchResponse {
    const rawLimit = opts?.limit ?? 20;
    const limit = Number.isFinite(rawLimit) ? Math.max(1, Math.trunc(rawLimit)) : 20;
    if (!opts?.need_facets && limit <= FAST_MAX_LIMIT && this.handle) {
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

      const qBuf = encodeCStringInto(query, this.queryScratch);
      const stBuf = f?.status ? encodeCStringInto(f.status, this.statusScratch) : null;
      const catBuf = f?.category ? encodeCStringInto(f.category, this.categoryScratch) : null;

      const count = this.lib.symbols.talon_search_fast(
        this.handle,
        ptr(qBuf),
        limit,
        flags,
        f?.tenant_id ?? 0,
        f?.year_min ?? 0,
        f?.year_max ?? 0,
        stBuf ? ptr(stBuf) : null,
        catBuf ? ptr(catBuf) : null,
        this.fastIdsPtr,
        this.fastScoresPtr,
        this.fastTotalPtr,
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
    });
    return r.search ?? { hits: [], total_hits: 0 };
  }

  searchStructured(request: SearchRequest): SearchResponse {
    const r = this.exec({ op: "search", request });
    return r.search ?? { hits: [], total_hits: 0 };
  }

  upsert(doc: DocInput): void {
    this.exec({ op: "upsert", doc });
  }

  upsertBatch(docs: DocInput[]): number {
    return this.exec({ op: "upsert_batch", docs }).count ?? 0;
  }

  delete(id: number): void {
    this.exec({ op: "delete", id });
  }

  compact(threads = 4): SegmentMeta {
    const r = this.exec({ op: "compact", threads });
    if (!r.meta) {
      throw new Error("compact returned no metadata");
    }
    return r.meta;
  }

  stats(): SegmentMeta {
    const r = this.exec({ op: "stats" });
    if (!r.meta) {
      throw new Error("stats returned no metadata");
    }
    return r.meta;
  }

  close(): void {
    if (this.handle) {
      this.lib.symbols.talon_close(this.handle);
      this.handle = null;
    }
  }

  [Symbol.dispose](): void {
    this.close();
  }
}

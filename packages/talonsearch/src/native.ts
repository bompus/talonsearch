import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  TalonNativeIndexBase,
  cstr,
  encodeCStringInto,
  keepAlive,
  nativeLibFilename,
  type NativeBackend,
  type NativeBuildInfo,
} from "./native-core.ts";
import { readIndexConfig } from "./config.ts";
import type { DocId, DocInput, IndexSchema } from "./types.ts";

export type { NativeBuildInfo } from "./native-core.ts";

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
      const index = syms.talon_create_empty(ptr(d), ptr(s));
      keepAlive(d, s);
      return index;
    },
    openOrCreate(indexDir, schemaJson) {
      const d = cstr(indexDir);
      const s = cstr(schemaJson);
      const index = syms.talon_open_or_create(ptr(d), ptr(s));
      keepAlive(d, s);
      return index;
    },
    buildAndOpen(jsonlPath, indexDir, schemaJson, threads) {
      const j = cstr(jsonlPath);
      const d = cstr(indexDir);
      const s = cstr(schemaJson);
      const index = syms.talon_build_and_open(ptr(j), ptr(d), ptr(s), threads);
      keepAlive(j, d, s);
      return index;
    },
    open(indexDir) {
      const d = cstr(indexDir);
      const index = syms.talon_open(ptr(d));
      keepAlive(d);
      return index;
    },
    openReadOnlyLive(indexDir) {
      const d = cstr(indexDir);
      const index = syms.talon_open_read_only_live(ptr(d));
      keepAlive(d);
      return index;
    },
    bindFastSearch(handle, outIds, outScores, outTotal) {
      const idsPtr = ptr(outIds);
      const scoresPtr = ptr(outScores);
      const totalPtr = ptr(outTotal);
      // Over their own ArrayBuffers so that they never move; see `native-bun.ts`.
      const queryScratch = new Uint8Array(new ArrayBuffer(512));
      const statusScratch = new Uint8Array(new ArrayBuffer(128));
      const categoryScratch = new Uint8Array(new ArrayBuffer(128));
      const queryScratchPtr = ptr(queryScratch);
      const statusScratchPtr = ptr(statusScratch);
      const categoryScratchPtr = ptr(categoryScratch);
      return (query, limit, flags, tenantId, yearMin, yearMax, status, category) => {
        const qBuf = encodeCStringInto(query, queryScratch);
        const qPtr = qBuf === queryScratch ? queryScratchPtr : ptr(qBuf);
        let stPtr: unknown = null;
        let stBuf: Uint8Array = statusScratch;
        if (status !== null) {
          stBuf = encodeCStringInto(status, statusScratch);
          stPtr = stBuf === statusScratch ? statusScratchPtr : ptr(stBuf);
        }
        let catPtr: unknown = null;
        let catBuf: Uint8Array = categoryScratch;
        if (category !== null) {
          catBuf = encodeCStringInto(category, categoryScratch);
          catPtr = catBuf === categoryScratch ? categoryScratchPtr : ptr(catBuf);
        }
        const count = syms.talon_search_fast(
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
        // Text too long for the kept buffers is in temporary ones.
        if (qBuf !== queryScratch || stBuf !== statusScratch || catBuf !== categoryScratch) {
          keepAlive(qBuf, stBuf, catBuf);
        }
        if (count === 0) {
          const errPtr = syms.talon_last_error();
          if (errPtr) {
            throw new Error(`talonsearch: ${new CString(errPtr).toString()}`);
          }
        }
        return count;
      };
    },
    execJson(handle, cmdJson) {
      const pBuf = cstr(cmdJson);
      const resPtr = syms.talon_exec_json(handle, ptr(pBuf));
      keepAlive(pBuf);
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
export class TalonNativeIndex<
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

  /** Return the embedded native library build version (`"<semver>+<git_sha>"`). */
  static version(libPath?: string): string {
    return loadBackend(libPath).version();
  }

  /** Return structured native library build provenance (`{ version, git_sha, build_version }`). */
  static buildInfo(libPath?: string): NativeBuildInfo {
    return loadBackend(libPath).buildInfo();
  }

  /** Create a brand-new empty index (throws if `indexDir` already contains an index). */
  static createEmpty<D extends object = DocInput, Id extends DocId = number>(
    indexDir: string,
    opts?: { schema?: IndexSchema; libPath?: string },
  ): TalonNativeIndex<D, Id> {
    const schemaJson = opts?.schema ? JSON.stringify(opts.schema) : "";
    return TalonNativeIndex.openWith<D, Id>(opts?.libPath, `talon_create_empty(${indexDir})`, (b) =>
      b.createEmpty(indexDir, schemaJson),
    );
  }

  /** Open an existing index in read-write mode, or create a new empty one if absent. */
  static openOrCreate<D extends object = DocInput, Id extends DocId = number>(
    indexDir: string,
    opts?: { schema?: IndexSchema; libPath?: string },
  ): TalonNativeIndex<D, Id> {
    const schemaJson = opts?.schema ? JSON.stringify(opts.schema) : "";
    return TalonNativeIndex.openWith<D, Id>(
      opts?.libPath,
      `talon_open_or_create(${indexDir})`,
      (b) => b.openOrCreate(indexDir, schemaJson),
    );
  }

  /**
   * Opens an index described in `talonsearch.json`, creating it if absent. Use `readOnly` when a
   * server or another process writes to it.
   */
  static fromConfig<D extends object = DocInput, Id extends DocId = number>(
    name: string,
    opts?: { config?: string; readOnly?: boolean; libPath?: string },
  ): TalonNativeIndex<D, Id> {
    const { dir, schema } = readIndexConfig(name, opts?.config);
    return opts?.readOnly
      ? TalonNativeIndex.openReadOnlyLive<D, Id>(dir, opts)
      : TalonNativeIndex.openOrCreate<D, Id>(dir, { schema, libPath: opts?.libPath });
  }

  static buildAndOpen<D extends object = DocInput, Id extends DocId = number>(
    jsonlPath: string,
    indexDir: string,
    opts?: { schema?: IndexSchema; threads?: number; libPath?: string },
  ): TalonNativeIndex<D, Id> {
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
    return TalonNativeIndex.openWith<D, Id>(opts?.libPath, `talon_open(${indexDir})`, (b) =>
      b.open(indexDir),
    );
  }

  /**
   * Open a writer's index directory in zero-IPC `read_only_live` mode.
   * Automatically reflects live L0 WAL writes, flushes, and L1 compactions via `state.shm`.
   */
  static openReadOnlyLive<D extends object = DocInput, Id extends DocId = number>(
    indexDir: string,
    opts?: { libPath?: string },
  ): TalonNativeIndex<D, Id> {
    return TalonNativeIndex.openWith<D, Id>(
      opts?.libPath,
      `talon_open_read_only_live(${indexDir})`,
      (b) => b.openReadOnlyLive(indexDir),
    );
  }
}

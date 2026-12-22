import { CString, FFIType, dlopen, ptr, type Pointer } from "bun:ffi";
import fs from "node:fs";
import path from "node:path";
import {
  cstr,
  encodeCStringInto,
  keepAlive,
  nativeIndexClass,
  nativeLibFilename,
  type NativeBackend,
  type NativeBuildInfo,
  type NativeIndexClass,
  type TalonNativeIndexBase,
} from "./native-core.ts";
import type { DocId, DocInput } from "./types.ts";

// A consumer that emits declarations can only name types this entry point exports.
export type { NativeBuildInfo, NativeIndexClass, TalonNativeIndexBase } from "./native-core.ts";
export type { DocInput } from "./types.ts";

const backendCache = new Map<string, NativeBackend>();

/**
 * Resolves the native `talonsearch_ffi` shared library without `createRequire` or
 * `import.meta.url`, so Bun `--compile --trim` bundles cleanly with zero `TS100098` warnings.
 *
 * Resolution order:
 * 1. Explicit `explicitPath` argument
 * 2. `TALONSEARCH_LIB_PATH` environment variable
 * 3. Installed `node_modules/@talonsearch/<platform>-<arch>/<file>` (from `process.cwd()`)
 * 4. Local workspace build (`target/release/<file>` from `process.cwd()`)
 * 5. Executable sibling (`<dirname(execPath)>/<file>` or `<dirname(execPath)>/lib/<file>`)
 * 6. User-installed atomic release (`${TALONSEARCH_PREFIX:-$HOME/.local}/share/talonsearch/current/lib/<file>` / `~/.local/lib/<file>`)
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
  const pkgDir = `${process.platform}-${process.arch}`;
  const cwd = process.cwd();

  const nmCandidate = path.join(cwd, "node_modules", "@talonsearch", pkgDir, file);
  if (fs.existsSync(nmCandidate)) {
    return nmCandidate;
  }

  const localRelease = path.join(cwd, "target", "release", file);
  if (fs.existsSync(localRelease)) {
    return localRelease;
  }

  const execDir = path.dirname(process.execPath);
  const execSibling = path.join(execDir, file);
  if (fs.existsSync(execSibling)) {
    return execSibling;
  }
  const execLibSibling = path.join(execDir, "lib", file);
  if (fs.existsSync(execLibSibling)) {
    return execLibSibling;
  }

  const prefix = process.env["TALONSEARCH_PREFIX"];
  const home = process.env["HOME"];
  const basePrefix = prefix || (home ? path.join(home, ".local") : "");
  if (basePrefix) {
    const currentInstalled = path.join(basePrefix, "share", "talonsearch", "current", "lib", file);
    if (fs.existsSync(currentInstalled)) {
      return currentInstalled;
    }
    const userInstalled = path.join(basePrefix, "lib", file);
    if (fs.existsSync(userInstalled)) {
      return userInstalled;
    }
  }

  throw new Error(
    `Could not locate TalonSearch native library (${file}). Install @talonsearch/${pkgDir}, set TALONSEARCH_LIB_PATH, or run \`cargo build --release -p talonsearch-ffi\`.`,
  );
}

function loadBunBackend(resolvedPath: string): NativeBackend {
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
      const h = handle as Pointer;
      const idsPtr = ptr(outIds);
      const scoresPtr = ptr(outScores);
      const totalPtr = ptr(outTotal);
      // Their addresses are taken once, so they must never move. Bun may move the memory of a small
      // typed array, but not of one made over its own ArrayBuffer.
      const queryScratch = new Uint8Array(new ArrayBuffer(512));
      const statusScratch = new Uint8Array(new ArrayBuffer(128));
      const categoryScratch = new Uint8Array(new ArrayBuffer(128));
      const queryScratchPtr = ptr(queryScratch);
      const statusScratchPtr = ptr(statusScratch);
      const categoryScratchPtr = ptr(categoryScratch);
      return (query, limit, flags, tenantId, yearMin, yearMax, status, category) => {
        const qBuf = encodeCStringInto(query, queryScratch);
        const qPtr = qBuf === queryScratch ? queryScratchPtr : ptr(qBuf);
        let stPtr: Pointer | null = null;
        let stBuf: Uint8Array = statusScratch;
        if (status !== null) {
          stBuf = encodeCStringInto(status, statusScratch);
          stPtr = stBuf === statusScratch ? statusScratchPtr : ptr(stBuf);
        }
        let catPtr: Pointer | null = null;
        let catBuf: Uint8Array = categoryScratch;
        if (category !== null) {
          catBuf = encodeCStringInto(category, categoryScratch);
          catPtr = catBuf === categoryScratch ? categoryScratchPtr : ptr(catBuf);
        }
        const count = syms.talon_search_fast(
          h,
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
      const resPtr = syms.talon_exec_json(handle as Pointer, ptr(pBuf));
      keepAlive(pBuf);
      if (!resPtr) {
        return null;
      }
      const raw = new CString(resPtr).toString();
      syms.talon_free_str(resPtr);
      return raw;
    },
    close(handle) {
      syms.talon_close(handle as Pointer);
    },
    lastError() {
      const errPtr = syms.talon_last_error();
      return errPtr ? new CString(errPtr).toString() : null;
    },
  };
}

function loadBackend(libPath?: string): NativeBackend {
  const resolved = resolveNativeLibraryPath(libPath);
  let cached = backendCache.get(resolved);
  if (!cached) {
    cached = loadBunBackend(resolved);
    backendCache.set(resolved, cached);
  }
  return cached;
}

/**
 * Ultra-low-latency in-process native client for TalonSearch using static `bun:ffi` imports
 * (zero `createRequire`, zero `import.meta.url` — fully compatible with Bun `--compile --trim`).
 */
export const TalonNativeIndex: NativeIndexClass = nativeIndexClass(loadBackend);
export type TalonNativeIndex<
  D extends object = DocInput,
  Id extends DocId = number,
> = TalonNativeIndexBase<D, Id>;

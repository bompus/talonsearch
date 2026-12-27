import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  libPathFromEnv,
  nativeIndexClass,
  nativeLibFilename,
  type NativeBackend,
  type NativeBuildInfo,
  type NativeIndexClass,
  type TalonNativeIndexBase,
} from "./native-core.ts";
import { loadBunBackend, type BunFfi } from "./native-ffi.ts";
import type { DocId, DocInput } from "./types.ts";

// A consumer that emits declarations can only name types this entry point exports.
export type { NativeBuildInfo, NativeIndexClass, TalonNativeIndexBase } from "./native-core.ts";
export type { DocInput } from "./types.ts";

interface NapiAddon {
  version(): string;
  buildInfo(): string;
  createEmpty(indexDir: string, schemaJson: string): unknown;
  openOrCreate(indexDir: string, schemaJson: string): unknown;
  buildAndOpen(jsonlPath: string, indexDir: string, schemaJson: string, threads: number): unknown;
  open(indexDir: string): unknown;
  upgrade(indexDir: string): unknown;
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
  execJson(handle: unknown, command: Uint8Array): string | null;
  execJsonSeveral(command: Uint8Array, ...handles: unknown[]): string | null;
  searchIds(handle: unknown, command: Uint8Array): ArrayBuffer;
  close(handle: unknown): void;
  lastError(): string | null;
}

const backendCache = new Map<string, NativeBackend>();

function moduleDir(): string {
  return path.dirname(fileURLToPath(import.meta.url));
}

/**
 * Resolves the native `talonsearch_ffi` shared library in order:
 * 1. Explicit `libPath` argument
 * 2. `TALONSEARCH_LIB_PATH` environment variable, which must name an existing file
 * 3. Versioned release sibling (`../../lib/<file>` alongside an installed `sdk/dist/` release)
 * 4. Precompiled `@talonsearch/<platform>-<arch>` optionalDependency
 * 5. Local workspace build (`target/release/libtalonsearch_ffi.{so,dylib,dll}`)
 * 6. User-installed current release (`~/.local/share/talonsearch/current/lib/<file>` / `~/.local/lib/<file>`)
 */
export function resolveNativeLibraryPath(explicitPath?: string): string {
  if (explicitPath) {
    return explicitPath;
  }
  const envPath = libPathFromEnv();
  if (envPath) {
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
    version: () => addon.version(),
    buildInfo: () => JSON.parse(addon.buildInfo()) as NativeBuildInfo,
    createEmpty: (indexDir, schemaJson) => addon.createEmpty(indexDir, schemaJson) ?? null,
    openOrCreate: (indexDir, schemaJson) => addon.openOrCreate(indexDir, schemaJson) ?? null,
    buildAndOpen: (jsonlPath, indexDir, schemaJson, threads) =>
      addon.buildAndOpen(jsonlPath, indexDir, schemaJson, threads) ?? null,
    open: (indexDir) => addon.open(indexDir) ?? null,
    upgrade: (indexDir) => addon.upgrade(indexDir) ?? null,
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
    execJson: (handle, command) => addon.execJson(handle, command),
    execJsonSeveral: (handles, command) => addon.execJsonSeveral(command, ...handles),
    searchIds: (handle, command) => addon.searchIds(handle, command),
    close: (handle) => addon.close(handle),
    lastError: () => addon.lastError(),
  };
}

function loadBackend(libPath?: string): NativeBackend {
  const resolved = resolveNativeLibraryPath(libPath);
  let cached = backendCache.get(resolved);
  if (!cached) {
    const isBun = typeof (globalThis as { Bun?: unknown }).Bun !== "undefined";
    cached = isBun
      ? loadBunBackend(createRequire(import.meta.url)("bun:ffi") as BunFfi, resolved)
      : loadNapiBackend(resolved);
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
export const TalonNativeIndex: NativeIndexClass = nativeIndexClass(loadBackend);
export type TalonNativeIndex<
  D extends object = DocInput,
  Id extends DocId = number,
> = TalonNativeIndexBase<D, Id>;

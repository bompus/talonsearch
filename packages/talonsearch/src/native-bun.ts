import { CString, FFIType, dlopen, ptr, toArrayBuffer } from "bun:ffi";
import fs from "node:fs";
import path from "node:path";
import {
  libPathFromEnv,
  nativeIndexClass,
  nativeLibFilename,
  type NativeBackend,
  type NativeIndexClass,
  type TalonNativeIndexBase,
} from "./native-core.ts";
import { loadBunBackend } from "./native-ffi.ts";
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
 * 2. `TALONSEARCH_LIB_PATH` environment variable, which must name an existing file
 * 3. Installed `@talonsearch/<platform>-<arch>`, found from this file, then from `process.cwd()`
 *    for a program made with `bun build --compile`
 * 4. Local workspace build (`target/release/<file>` from `process.cwd()`)
 * 5. Executable sibling (`<dirname(execPath)>/<file>` or `<dirname(execPath)>/lib/<file>`)
 * 6. User-installed atomic release (`${TALONSEARCH_PREFIX:-$HOME/.local}/share/talonsearch/current/lib/<file>` / `~/.local/lib/<file>`)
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
  const pkgDir = `${process.platform}-${process.arch}`;
  const cwd = process.cwd();

  try {
    return Bun.resolveSync(`@talonsearch/${pkgDir}/${file}`, import.meta.dir);
  } catch {
    // Not installed next to this file, or this file is inside a compiled program.
  }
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

function loadBackend(libPath?: string): NativeBackend {
  const resolved = resolveNativeLibraryPath(libPath);
  let cached = backendCache.get(resolved);
  if (!cached) {
    cached = loadBunBackend({ CString, FFIType, dlopen, ptr, toArrayBuffer }, resolved);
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

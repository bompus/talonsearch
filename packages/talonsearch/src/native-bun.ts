import { CString, FFIType, dlopen, ptr, toArrayBuffer } from "bun:ffi";
import fs from "node:fs";
import path from "node:path";
import {
  libPathFromEnv,
  nativeIndexClass,
  nativeLibFilename,
  ownLibrary,
  type NativeBackend,
  type NativeIndexClass,
  type TalonNativeIndexBase,
} from "./native-core.ts";
import { loadBunBackend } from "./native-ffi.ts";
import type { DocId, DocInput } from "./types.ts";

// A consumer that emits declarations can only name types this entry point exports.
export type { NativeBuildInfo, NativeIndexClass, TalonNativeIndexBase } from "./native-core.ts";
export type { DocInput, WriterHealth, WriterHealthState } from "./types.ts";

const backendCache = new Map<string, NativeBackend>();

/**
 * Resolves the native `talonsearch_ffi` shared library without `createRequire` or
 * `import.meta.url`, so Bun `--compile --trim` bundles cleanly with zero `TS100098` warnings.
 *
 * Resolution order:
 * 1. Explicit `explicitPath` argument
 * 2. `TALONSEARCH_LIB_PATH` environment variable, which must name an existing file
 * 3. In a program made with `bun build --compile`, beside it: `<file>`, `lib/<file>` or
 *    `node_modules/@bompus/talonsearch-<platform>-<arch>/<file>`. Otherwise the library of the installed release
 *    or of the checkout that this file is in, then the installed `@bompus/talonsearch-<platform>-<arch>`
 * 4. User-installed atomic release (`${TALONSEARCH_PREFIX:-$HOME/.local}/share/talonsearch/current/lib/<file>` / `~/.local/lib/<file>`)
 *
 * Never in the current folder: whoever made it could have put any code there.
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
  const pkg = `@bompus/talonsearch-${process.platform}-${process.arch}`;
  const candidates: string[] = [];
  if (Bun.isStandaloneExecutable) {
    // Bun would look for the package in the current folder too, and `import.meta.dir` can be the folder
    // of the source on the computer that compiled it.
    const dir = path.dirname(process.execPath);
    candidates.push(
      path.join(dir, file),
      path.join(dir, "lib", file),
      path.join(dir, "node_modules", pkg, file),
    );
  } else {
    const own = ownLibrary(import.meta.dir, file);
    if (own) {
      return own;
    }
    try {
      return Bun.resolveSync(`${pkg}/${file}`, import.meta.dir);
    } catch {
      // Not installed next to this file.
    }
  }

  const prefix = process.env["TALONSEARCH_PREFIX"];
  const home = process.env["HOME"];
  const basePrefix = prefix || (home ? path.join(home, ".local") : "");
  if (basePrefix) {
    candidates.push(
      path.join(basePrefix, "share", "talonsearch", "current", "lib", file),
      path.join(basePrefix, "lib", file),
    );
  }
  const found = candidates.find((candidate) => fs.existsSync(candidate));
  if (found) {
    return found;
  }

  throw new Error(
    `Could not locate TalonSearch native library (${file}). Install ${pkg}, set TALONSEARCH_LIB_PATH, or run \`cargo build --release -p talonsearch-ffi\`.`,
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

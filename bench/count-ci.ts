// Builds the native FFI library at the last release tag (or the fixed base commit recorded in
// bench/count-accepted.json before the first release) and at the current working tree, then runs
// bench/count.ts to fail on instruction or peak-memory regressions.
// Usage: bun bench/count-ci.ts [base-ref] [--limit <percent>] [--base-lib <path>] [--seed-base]
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { hasOwnTemp, runInOwnTemp } from "../scripts/own-temp.ts";
import { withoutGitVariables } from "../scripts/git-env.ts";
import { readBuildInfo } from "./count.ts";

const root = path.resolve(import.meta.dir, "..");
const acceptedFile = path.join(import.meta.dir, "count-accepted.json");

function run(command: string, args: string[], cwd: string, env = process.env): string {
  const res = spawnSync(command, args, { cwd, env, encoding: "utf8" });
  if (res.status !== 0) {
    throw new Error(`${command} ${args.join(" ")} failed:\n${res.stderr || res.stdout}`);
  }
  return res.stdout.trim();
}

function runInherited(command: string, args: string[], cwd: string, env = process.env): number {
  const res = spawnSync(command, args, { cwd, env, stdio: "inherit" });
  if (res.error) {
    throw res.error;
  }
  return res.status ?? 1;
}

/** Resolves the comparison ref: CLI override, latest v* release tag, or fixed base in count-accepted.json. */
export function resolveBaseRef(
  repoRoot: string,
  configPath: string,
  override?: string,
): { ref: string; sha: string } {
  const gitEnv = withoutGitVariables(process.env);
  let ref = override;
  if (!ref) {
    const tag = spawnSync("git", ["describe", "--tags", "--abbrev=0", "--match=v*"], {
      cwd: repoRoot,
      env: gitEnv,
      encoding: "utf8",
    });
    if (tag.status === 0 && tag.stdout.trim()) {
      ref = tag.stdout.trim();
    } else {
      const cfg = JSON.parse(fs.readFileSync(configPath, "utf8")) as { base?: unknown };
      if (typeof cfg.base !== "string" || !cfg.base.trim()) {
        throw new Error(`${configPath}: missing "base" commit and no v* tag exists`);
      }
      ref = cfg.base.trim();
    }
  }
  const sha = run("git", ["rev-parse", "--verify", `${ref}^{commit}`], repoRoot, gitEnv);
  return { ref, sha };
}

function buildFfi(dir: string, targetDir: string, gitSha: string, bunZstd: string): string {
  const env = {
    ...process.env,
    CARGO_TARGET_DIR: targetDir,
    TALONSEARCH_GIT_SHA: gitSha.slice(0, 12),
    TALONSEARCH_BUN_ZSTD: bunZstd,
  };
  const status = runInherited(
    "cargo",
    ["build", "--release", "--locked", "-p", "talonsearch-ffi"],
    dir,
    env,
  );
  if (status !== 0) {
    throw new Error(`cargo build failed in ${dir} (exit ${status})`);
  }
  return path.join(targetDir, "release", "libtalonsearch_ffi.so");
}

interface BaseCacheMeta {
  git_sha: string;
  zstd: "bun" | "c";
  profile: "release";
  sha256: string;
}

function fileSha256(filePath: string): string {
  return createHash("sha256").update(fs.readFileSync(filePath)).digest("hex");
}

function cacheMetaPath(libPath: string): string {
  return `${libPath}.meta.json`;
}

/** Writes release-profile cache metadata tied to the library digest so quick builds are never reused. */
export function writeBaseCacheMeta(libPath: string, sha: string, zstd: "bun" | "c"): void {
  const meta: BaseCacheMeta = {
    git_sha: sha.slice(0, 12),
    zstd,
    profile: "release",
    sha256: fileSha256(libPath),
  };
  fs.writeFileSync(cacheMetaPath(libPath), `${JSON.stringify(meta, null, 2)}\n`);
}

/** Checks whether a cached base library matches the requested commit SHA, zstd backend, and release cache metadata. */
export function cachedBaseMatches(
  libPath: string,
  expectedSha: string,
  expectedZstd: "bun" | "c",
): boolean {
  const metaPath = cacheMetaPath(libPath);
  if (!fs.existsSync(libPath) || !fs.existsSync(metaPath)) {
    return false;
  }
  try {
    const meta = JSON.parse(fs.readFileSync(metaPath, "utf8")) as Partial<BaseCacheMeta>;
    const shortSha = expectedSha.slice(0, 12);
    if (
      meta.profile !== "release" ||
      meta.git_sha !== shortSha ||
      meta.zstd !== expectedZstd ||
      typeof meta.sha256 !== "string" ||
      meta.sha256 !== fileSha256(libPath)
    ) {
      return false;
    }
    const info = readBuildInfo(libPath);
    return info.git_sha === shortSha && info.zstd === expectedZstd;
  } catch {
    return false;
  }
}

if (import.meta.main) {
  const args = process.argv.slice(2);
  if (!hasOwnTemp()) {
    process.exit(await runInOwnTemp(process.execPath, [import.meta.path, ...args]));
  }
  let baseOverride: string | undefined;
  let limit: string | undefined;
  let seedBase = false;
  let baseLibPath = process.env["TALONSEARCH_COUNT_BASE_LIB"];
  const requireValue = (flag: string, next: string | undefined): string => {
    if (!next || next.startsWith("-")) {
      throw new Error(`${flag} requires a value`);
    }
    return next;
  };
  for (let i = 0; i < args.length; i++) {
    const arg = args[i]!;
    if (arg === "--limit") {
      limit = requireValue(arg, args[++i]);
    } else if (arg === "--base-lib") {
      baseLibPath = requireValue(arg, args[++i]);
    } else if (arg === "--seed-base") {
      seedBase = true;
    } else if (!arg.startsWith("-") && !baseOverride) {
      baseOverride = arg;
    } else {
      throw new Error(
        `unexpected argument: ${arg}\nusage: bun bench/count-ci.ts [base-ref] [--limit <percent>] [--base-lib <path>] [--seed-base]`,
      );
    }
  }
  if (seedBase && !baseLibPath) {
    throw new Error("--seed-base requires --base-lib or TALONSEARCH_COUNT_BASE_LIB");
  }
  if (seedBase && limit !== undefined) {
    throw new Error("--seed-base cannot be combined with --limit");
  }

  const { ref, sha } = resolveBaseRef(root, acceptedFile, baseOverride);
  // Keep both builds on the same zstd backend (C zstd by default, matching ARM64 CI runners).
  const bunZstd = process.env["TALONSEARCH_BUN_ZSTD"] ?? "";
  const expectedZstd: "bun" | "c" = bunZstd ? "bun" : "c";
  const work = fs.mkdtempSync(path.join(os.tmpdir(), "count-ci-"));
  try {
    const targetDir = process.env["TALONSEARCH_COUNT_TARGET_DIR"]
      ? path.resolve(process.env["TALONSEARCH_COUNT_TARGET_DIR"])
      : path.join(work, "head-target");
    let olderLib: string;
    const resolvedBaseLib = baseLibPath ? path.resolve(baseLibPath) : undefined;
    if (resolvedBaseLib && cachedBaseMatches(resolvedBaseLib, sha, expectedZstd)) {
      olderLib = resolvedBaseLib;
      console.log(
        `Using cached base library for ${ref} (${sha.slice(0, 12)}, zstd=${expectedZstd}): ${olderLib}`,
      );
    } else {
      if (resolvedBaseLib && fs.existsSync(resolvedBaseLib)) {
        console.log(
          `Cached base library at ${resolvedBaseLib} does not match ${sha.slice(0, 12)} (zstd=${expectedZstd}); rebuilding...`,
        );
      }
      const baseSrc = path.join(work, "base-src");
      const baseTar = path.join(work, "base.tar");
      fs.mkdirSync(baseSrc);
      const gitEnv = withoutGitVariables(process.env);
      run("git", ["archive", `--output=${baseTar}`, sha], root, gitEnv);
      run("tar", ["-xf", baseTar, "-C", baseSrc], root);
      console.log(`Building base talonsearch-ffi at ${ref} (${sha.slice(0, 12)})...`);
      const builtBase = buildFfi(baseSrc, path.join(work, "base-target"), sha, bunZstd);
      olderLib = path.join(work, "base.so");
      fs.copyFileSync(builtBase, olderLib);
      if (resolvedBaseLib) {
        fs.mkdirSync(path.dirname(resolvedBaseLib), { recursive: true });
        fs.copyFileSync(builtBase, resolvedBaseLib);
        writeBaseCacheMeta(resolvedBaseLib, sha, expectedZstd);
      }
    }

    if (seedBase) {
      if (!resolvedBaseLib || !cachedBaseMatches(resolvedBaseLib, sha, expectedZstd)) {
        throw new Error(`Seeded base library failed verification: ${resolvedBaseLib ?? "(unset)"}`);
      }
      console.log(
        `Seeded base library for ${ref} (${sha.slice(0, 12)}, zstd=${expectedZstd}): ${resolvedBaseLib}`,
      );
    } else {
      const headSha = run("git", ["rev-parse", "HEAD"], root, withoutGitVariables(process.env));
      console.log(`Building current talonsearch-ffi (${headSha.slice(0, 12)})...`);
      const headLib = buildFfi(root, targetDir, headSha, bunZstd);

      const countArgs = [
        path.join(import.meta.dir, "count.ts"),
        olderLib,
        "--lib",
        headLib,
        "--no-build",
        "--accepted",
        acceptedFile,
        "--base-ref",
        ref,
      ];
      if (limit !== undefined) {
        countArgs.push("--limit", limit);
      }
      const started = Date.now();
      const status = runInherited(process.execPath, countArgs, root);
      const secs = ((Date.now() - started) / 1000).toFixed(1);
      console.log(
        `Instruction and memory check against ${ref} (${sha.slice(0, 12)}) finished in ${secs}s`,
      );
      process.exitCode = status;
    }
  } finally {
    fs.rmSync(work, { recursive: true, force: true });
  }
}

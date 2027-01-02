#!/usr/bin/env bun
// Verifies the saved performance comparison against the previous release tag (bench/results/last-release.json).
// and the times, memory, sizes and builds (bench/results/release-metrics.json).
// Never runs benchmarks or compiles native code; it only reads the recorded JSON and git metadata.
// Usage: bun scripts/check-last-release.ts [v<version>]
// Accepted regressions in bench/results/last-release.json use metric-qualified keys:
//   "instructions:<row>", "memory:<row>", "growth:<row>", or "disk:<row>".
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { problemsOf } from "../bench/release-rows.ts";
import { withoutGitVariables } from "./git-env.ts";

export const LAST_RELEASE_FILE = "bench/results/last-release.json";
export const METRICS_FILE = "bench/results/release-metrics.json";
export const COUNT_LIMIT_PERCENT = 0.5;
export const DISK_LIMIT_PERCENT = 2;
export const EXTRA_INPUT_PATHS = [
  ".cargo",
  "Cargo.toml",
  "Cargo.lock",
  "bench/count.ts",
  "bench/growth.ts",
  "bench/corpus.ts",
  "bench/measure.ts",
] as const;
export const RELEASE_INPUT_PATHS = ["crates", "native", "packages", ...EXTRA_INPUT_PATHS] as const;

export const INSTRUCTION_ROWS = [
  "one word",
  "one rare word",
  "two words",
  "either of two words",
  "phrase",
  "part of a word",
  "typo",
  "newest first",
  "with documents",
  "with highlights",
  "customer filter",
  "customer filter, most",
  "status",
  "status, most",
  "status and year",
  "status and year, most",
  "year",
  "year, most",
  "write",
  "merge",
] as const;

export const MEMORY_ROWS = [
  "import",
  "own fields",
  "one ID",
  "one ID, own",
  "searches",
  "merge of all",
] as const;

/** Fixed-corpus index size rows (bench/count.ts builds the corpus index measured here). */
export const DISK_ROWS = ["corpus"] as const;

export const GROWTH_ROWS = [
  "word",
  "changing word",
  "exclude",
  "IDs",
  "newest",
  "year",
  "new price",
  "phrase",
  "year exact",
  "new price exact",
  "phrase exact",
  "updated word",
  "updated changing word",
  "updated exclude",
  "updated IDs",
  "updated newest",
  "updated year",
  "updated new price",
  "updated phrase",
  "updated year exact",
  "updated new price exact",
  "updated phrase exact",
] as const;

export const GROWTH_LIMITS: Readonly<Record<string, number>> = {
  word: 2,
  exclude: 2,
  year: 2,
  phrase: 2,
  "year exact": 2,
  "updated word": 2,
  "updated exclude": 2,
  "updated year": 2,
  "updated phrase": 2,
  "updated year exact": 5,
};

export interface CountRow {
  before: number;
  after: number;
  changePercent: number;
  over: boolean;
}

export interface GrowthRow {
  before: number;
  after: number;
  growth: number;
  limit: number | null;
  over: boolean;
}

export interface ReleaseInputs {
  cratesTree: string;
  nativeTree: string;
  packagesTree: string;
  buildInputsHash: string;
}

export interface BuildIdentity {
  version: string;
  git_sha: string;
  zstd?: string;
}

export interface LastReleaseRecord extends ReleaseInputs {
  version: string;
  previousTag: string;
  date: string;
  count?: {
    limitPercent: number;
    instructions: Record<string, CountRow>;
    memoryMiB: Record<string, CountRow>;
    diskMB?: Record<string, CountRow>;
  };
  growth?: {
    rows: Record<string, GrowthRow>;
  };
  accepted: Record<string, string>;
}

export function usesMoreMemory(before: number, after: number): boolean {
  return after > before * 1.05 && after > before + 4;
}

function git(root: string, args: string[]): { status: number; stdout: string; stderr: string } {
  const run = spawnSync("git", args, {
    cwd: root,
    env: withoutGitVariables(process.env),
    encoding: "utf8",
  });
  if (run.error) {
    return { status: 1, stdout: "", stderr: run.error.message };
  }
  return {
    status: run.status ?? 1,
    stdout: run.stdout.trim(),
    stderr: run.stderr.trim(),
  };
}

/**
 * Returns the newest reachable `v[0-9]*` release tag before `excludeVersion`, or `null` when
 * git proves no earlier release tag exists in a complete (non-shallow) repository.
 * Throws on any git failure or shallow clone so errors never silently skip the gate.
 */
export function previousReleaseTag(root: string, excludeVersion: string): string | null {
  const shallow = git(root, ["rev-parse", "--is-shallow-repository"]);
  if (shallow.status !== 0) {
    throw new Error(`git rev-parse --is-shallow-repository failed: ${shallow.stderr}`);
  }
  if (shallow.stdout === "true") {
    throw new Error(
      "shallow repository cannot prove whether an earlier release tag exists; fetch full history and tags",
    );
  }
  const tag = excludeVersion.startsWith("v") ? excludeVersion : `v${excludeVersion}`;
  const listed = git(root, ["tag", "--merged", "HEAD", "--sort=-v:refname", "--list", "v[0-9]*"]);
  if (listed.status !== 0) {
    throw new Error(`git tag --merged HEAD failed: ${listed.stderr}`);
  }
  const earlier = listed.stdout
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line.length > 0 && line !== tag);
  return earlier[0] ?? null;
}

/** Committed hashes of all engine, package, Cargo, and benchmark workload inputs. */
export function currentReleaseInputs(root: string): ReleaseInputs {
  const treeOf = (dir: string): string => {
    const res = git(root, ["rev-parse", `HEAD:${dir}`]);
    if (res.status !== 0 || !res.stdout) {
      throw new Error(`git rev-parse HEAD:${dir} failed: ${res.stderr}`);
    }
    return res.stdout;
  };
  const extraTree = git(root, ["ls-tree", "HEAD", "--", ...EXTRA_INPUT_PATHS]);
  if (extraTree.status !== 0) {
    throw new Error(`git ls-tree HEAD build inputs failed: ${extraTree.stderr}`);
  }
  const buildInputsHash = createHash("sha256").update(extraTree.stdout).digest("hex");
  return {
    cratesTree: treeOf("crates"),
    nativeTree: treeOf("native"),
    packagesTree: treeOf("packages"),
    buildInputsHash,
  };
}

function inputsEqual(a: ReleaseInputs, b: ReleaseInputs): boolean {
  return (
    a.cratesTree === b.cratesTree &&
    a.nativeTree === b.nativeTree &&
    a.packagesTree === b.packagesTree &&
    a.buildInputsHash === b.buildInputsHash
  );
}

/** Refuses to record measurements when any build or benchmark workload input has uncommitted changes. */
export function assertCleanReleaseInputs(root: string): void {
  const status = git(root, ["status", "--porcelain", "--", ...RELEASE_INPUT_PATHS]);
  if (status.status !== 0) {
    throw new Error(`git status failed: ${status.stderr}`);
  }
  const untracked = git(root, [
    "ls-files",
    "--others",
    "--exclude-standard",
    "--",
    ...RELEASE_INPUT_PATHS,
  ]);
  if (untracked.status !== 0) {
    throw new Error(`git ls-files failed: ${untracked.stderr}`);
  }
  const dirty = [status.stdout, untracked.stdout].filter(Boolean).join("\n");
  if (dirty.length > 0) {
    throw new Error(
      `refusing to record with uncommitted build inputs; commit or discard first:\n${dirty}`,
    );
  }
}

function resolveCommitSha(root: string, ref: string): string {
  const res = git(root, ["rev-parse", "--verify", `${ref}^{commit}`]);
  if (res.status !== 0 || !res.stdout) {
    throw new Error(`cannot resolve commit for '${ref}': ${res.stderr}`);
  }
  return res.stdout;
}

function assertBuildMatchesCommit(
  expectedSha: string,
  info: BuildIdentity,
  label: string,
  refLabel: string,
  platform: string,
  arch: string,
): void {
  const sha = info.git_sha.trim();
  if (!/^[0-9a-f]{7,40}$/i.test(sha) || !expectedSha.toLowerCase().startsWith(sha.toLowerCase())) {
    throw new Error(
      `${label} library reports git_sha '${sha}', expected ${refLabel} (${expectedSha.slice(0, 12)})`,
    );
  }
  // publish.yml builds Linux x86-64 releases with Bun's zstd; reject C-zstd fallbacks on that target.
  if (platform === "linux" && arch === "x64" && info.zstd !== "bun") {
    throw new Error(
      `${label} library reports zstd='${info.zstd ?? "unknown"}', expected 'bun' for linux-x64 release measurements`,
    );
  }
}

/**
 * Verifies the native library identities and captures the committed release inputs before timing.
 * Pass the returned `inputs` and `previousTag` to `recordLastReleaseSection` after timing.
 */
export function verifyRecordLibraries(
  root: string,
  ownInfo: BuildIdentity,
  olderInfo?: BuildIdentity,
  target: { platform?: string; arch?: string } = {},
): { previousTag: string; inputs: ReleaseInputs } {
  assertCleanReleaseInputs(root);
  const platform = target.platform ?? process.platform;
  const arch = target.arch ?? process.arch;
  const inputs = currentReleaseInputs(root);
  const headSha = resolveCommitSha(root, "HEAD");
  assertBuildMatchesCommit(headSha, ownInfo, "candidate", "HEAD", platform, arch);
  const version = packageVersion(root);
  const prevTag = previousReleaseTag(root, `v${version}`);
  if (!prevTag) {
    throw new Error(
      `no earlier release tag found before v${version}; last-release recording is only needed after the first release`,
    );
  }
  if (olderInfo) {
    const prevSha = resolveCommitSha(root, prevTag);
    if (prevSha === headSha) {
      throw new Error(
        `previous release tag ${prevTag} points to HEAD (${headSha.slice(0, 12)}); cannot compare a release with itself`,
      );
    }
    assertBuildMatchesCommit(prevSha, olderInfo, "previous", prevTag, platform, arch);
  }
  return { previousTag: prevTag, inputs };
}

export function packageVersion(root: string): string {
  const pkg = JSON.parse(
    fs.readFileSync(path.join(root, "packages/talonsearch/package.json"), "utf8"),
  ) as { version?: string };
  if (!pkg.version) {
    throw new Error("packages/talonsearch/package.json has no version");
  }
  return pkg.version;
}

/** Updates one section (`count` or `growth`) in `bench/results/last-release.json` for the verified committed inputs. */
export function recordLastReleaseSection(
  root: string,
  section:
    | { count: NonNullable<LastReleaseRecord["count"]> }
    | { growth: NonNullable<LastReleaseRecord["growth"]> },
  options: { file?: string; previousTag?: string; expectedInputs?: ReleaseInputs } = {},
): string {
  assertCleanReleaseInputs(root);
  const file = path.resolve(root, options.file ?? LAST_RELEASE_FILE);
  const version = packageVersion(root);
  const inputs = currentReleaseInputs(root);
  if (options.expectedInputs && !inputsEqual(inputs, options.expectedInputs)) {
    throw new Error(
      "refusing to save measurements: repository build inputs changed while the benchmark was running",
    );
  }
  const requiredPrev = previousReleaseTag(root, `v${version}`);
  if (!requiredPrev) {
    throw new Error(`no earlier release tag found before v${version}`);
  }
  if (options.previousTag && options.previousTag !== requiredPrev) {
    throw new Error(
      `previousTag '${options.previousTag}' does not match required previous release tag '${requiredPrev}'`,
    );
  }
  const prevTag = requiredPrev;

  if ("count" in section) {
    const limit = section.count.limitPercent;
    if (
      typeof limit !== "number" ||
      !Number.isFinite(limit) ||
      limit < 0 ||
      limit > COUNT_LIMIT_PERCENT
    ) {
      throw new Error(
        `recordLastReleaseSection: count.limitPercent (${String(limit)}) must be between 0 and ${COUNT_LIMIT_PERCENT}`,
      );
    }
    for (const row of INSTRUCTION_ROWS) {
      if (!(row in section.count.instructions)) {
        throw new Error(`recordLastReleaseSection: missing instruction row "${row}"`);
      }
    }
    for (const row of MEMORY_ROWS) {
      if (!(row in section.count.memoryMiB)) {
        throw new Error(`recordLastReleaseSection: missing memory row "${row}"`);
      }
    }
    const diskMB = section.count.diskMB ?? {};
    for (const row of DISK_ROWS) {
      if (!(row in diskMB)) {
        throw new Error(`recordLastReleaseSection: missing disk row "${row}"`);
      }
    }
  } else {
    for (const row of GROWTH_ROWS) {
      if (!(row in section.growth.rows)) {
        throw new Error(`recordLastReleaseSection: missing growth row "${row}"`);
      }
    }
  }

  let existing: Partial<LastReleaseRecord> = {};
  if (fs.existsSync(file)) {
    try {
      const parsed = JSON.parse(fs.readFileSync(file, "utf8")) as Partial<LastReleaseRecord>;
      if (
        parsed.version === version &&
        parsed.previousTag === prevTag &&
        parsed.cratesTree === inputs.cratesTree &&
        parsed.nativeTree === inputs.nativeTree &&
        parsed.packagesTree === inputs.packagesTree &&
        parsed.buildInputsHash === inputs.buildInputsHash
      ) {
        existing = parsed;
      }
    } catch {
      existing = {};
    }
  }

  const next: LastReleaseRecord = {
    version,
    previousTag: prevTag,
    cratesTree: inputs.cratesTree,
    nativeTree: inputs.nativeTree,
    packagesTree: inputs.packagesTree,
    buildInputsHash: inputs.buildInputsHash,
    date: new Date().toISOString().slice(0, 10),
    ...(existing.count ? { count: existing.count } : {}),
    ...(existing.growth ? { growth: existing.growth } : {}),
    ...section,
    accepted: existing.accepted ?? {},
  };

  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, `${JSON.stringify(next, null, 2)}\n`);
  return file;
}

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);

const hasReason = (accepted: Record<string, unknown>, key: string): boolean => {
  const value = accepted[key];
  return typeof value === "string" && value.trim().length >= 10;
};

const validPositive = (value: unknown): value is number =>
  typeof value === "number" && Number.isFinite(value) && value > 0;

export interface CheckResult {
  ok: boolean;
  message: string;
  problems: string[];
}

export function checkLastRelease(
  root: string,
  versionArg?: string,
  file = LAST_RELEASE_FILE,
): CheckResult {
  let pkgVersion: string;
  try {
    pkgVersion = packageVersion(root);
  } catch (error) {
    const problem = String(error);
    return { ok: false, message: problem, problems: [problem] };
  }
  const expectedTag = `v${pkgVersion}`;
  const rawVersion = versionArg ?? expectedTag;
  if (!/^v\d/.test(rawVersion)) {
    return {
      ok: false,
      message: `invalid version '${rawVersion}'; expected v<major>.<minor>.<patch>`,
      problems: [`invalid version '${rawVersion}'`],
    };
  }
  if (rawVersion !== expectedTag) {
    const problem = `requested version ${rawVersion} does not match packages/talonsearch/package.json (${expectedTag})`;
    return { ok: false, message: problem, problems: [problem] };
  }
  const version = pkgVersion;

  let prevTag: string | null;
  try {
    prevTag = previousReleaseTag(root, rawVersion);
  } catch (error) {
    const problem = `cannot determine previous release tag: ${String(error)}`;
    return { ok: false, message: problem, problems: [problem] };
  }
  if (!prevTag) {
    return {
      ok: true,
      message: `no earlier release tag before ${rawVersion}; last-release comparison skipped (first release)`,
      problems: [],
    };
  }

  const fullPath = path.resolve(root, file);
  if (!fs.existsSync(fullPath)) {
    const problem = `${file} is missing (previous release is ${prevTag}); run bench/count.ts --record and bench/growth.ts --record`;
    return { ok: false, message: problem, problems: [problem] };
  }

  let parsed: unknown;
  try {
    parsed = JSON.parse(fs.readFileSync(fullPath, "utf8"));
  } catch (error) {
    const problem = `${file} is not valid JSON: ${String(error)}`;
    return { ok: false, message: problem, problems: [problem] };
  }
  if (!isRecord(parsed)) {
    const problem = `${file} must contain a JSON object`;
    return { ok: false, message: problem, problems: [problem] };
  }
  const record = parsed;

  let inputs: ReleaseInputs;
  try {
    inputs = currentReleaseInputs(root);
  } catch (error) {
    const problem = `cannot read current release inputs: ${String(error)}`;
    return { ok: false, message: problem, problems: [problem] };
  }

  const problems: string[] = [];
  if (record.version !== version) {
    problems.push(
      `${file} was recorded for v${typeof record.version === "string" ? record.version : "none"}, not ${rawVersion}`,
    );
  }
  if (record.previousTag !== prevTag) {
    problems.push(
      `${file} compares against ${typeof record.previousTag === "string" && record.previousTag ? record.previousTag : "none"}, not ${prevTag}`,
    );
  }
  const recordedCrates = typeof record.cratesTree === "string" ? record.cratesTree : "";
  const recordedNative = typeof record.nativeTree === "string" ? record.nativeTree : "";
  const recordedPackages = typeof record.packagesTree === "string" ? record.packagesTree : "";
  const recordedBuild = typeof record.buildInputsHash === "string" ? record.buildInputsHash : "";
  if (
    recordedCrates !== inputs.cratesTree ||
    recordedNative !== inputs.nativeTree ||
    recordedPackages !== inputs.packagesTree ||
    recordedBuild !== inputs.buildInputsHash
  ) {
    problems.push(
      `${file} build inputs (${recordedCrates.slice(0, 8)}/${recordedNative.slice(0, 8)}/${recordedPackages.slice(0, 8)}/${recordedBuild.slice(0, 8)}) do not match HEAD (${inputs.cratesTree.slice(0, 8)}/${inputs.nativeTree.slice(0, 8)}/${inputs.packagesTree.slice(0, 8)}/${inputs.buildInputsHash.slice(0, 8)})`,
    );
  }

  const accepted = isRecord(record.accepted) ? record.accepted : {};
  let checkedRows = 0;
  let acceptedLosses = 0;

  if (!isRecord(record.count)) {
    problems.push(`${file} has no count section; run bun bench/count.ts <previous.so> --record`);
  } else {
    const limit = record.count.limitPercent;
    if (typeof limit !== "number" || !Number.isFinite(limit) || limit < 0) {
      problems.push(`${file} count.limitPercent must be a non-negative number`);
    }
    const effectiveLimit =
      typeof limit === "number" && Number.isFinite(limit) && limit >= 0
        ? Math.min(limit, COUNT_LIMIT_PERCENT)
        : COUNT_LIMIT_PERCENT;
    const instObj = isRecord(record.count.instructions) ? record.count.instructions : {};
    for (const required of INSTRUCTION_ROWS) {
      if (!(required in instObj)) {
        problems.push(`${file} count.instructions is missing required row "${required}"`);
      }
    }
    for (const [name, row] of Object.entries(instObj)) {
      checkedRows++;
      if (!isRecord(row) || !validPositive(row.before) || !validPositive(row.after)) {
        problems.push(`count.instructions["${name}"] has invalid before/after values`);
        continue;
      }
      const pct = (row.after / row.before - 1) * 100;
      const isOver = row.over === true || pct > effectiveLimit;
      if (isOver) {
        if (hasReason(accepted, `instructions:${name}`)) {
          acceptedLosses++;
        } else {
          problems.push(
            `instructions "${name}" grew by +${pct.toFixed(2)}% (${row.before} -> ${row.after}, limit ${effectiveLimit}%) without accepted["instructions:${name}"]`,
          );
        }
      }
    }

    const memObj = isRecord(record.count.memoryMiB) ? record.count.memoryMiB : {};
    for (const required of MEMORY_ROWS) {
      if (!(required in memObj)) {
        problems.push(`${file} count.memoryMiB is missing required row "${required}"`);
      }
    }
    for (const [name, row] of Object.entries(memObj)) {
      checkedRows++;
      if (!isRecord(row) || !validPositive(row.before) || !validPositive(row.after)) {
        problems.push(`count.memoryMiB["${name}"] has invalid before/after values`);
        continue;
      }
      const isOver = row.over === true || usesMoreMemory(row.before, row.after);
      if (isOver) {
        if (hasReason(accepted, `memory:${name}`)) {
          acceptedLosses++;
        } else {
          const pct = (row.after / row.before - 1) * 100;
          problems.push(
            `memory "${name}" grew by +${pct.toFixed(2)}% (${row.before.toFixed(1)} -> ${row.after.toFixed(1)} MiB) without accepted["memory:${name}"]`,
          );
        }
      }
    }

    const diskObj = isRecord(record.count.diskMB) ? record.count.diskMB : {};
    for (const required of DISK_ROWS) {
      if (!(required in diskObj)) {
        problems.push(`${file} count.diskMB is missing required row "${required}"`);
      }
    }
    for (const [name, row] of Object.entries(diskObj)) {
      checkedRows++;
      if (!isRecord(row) || !validPositive(row.before) || !validPositive(row.after)) {
        problems.push(`count.diskMB["${name}"] has invalid before/after values`);
        continue;
      }
      const pct = (row.after / row.before - 1) * 100;
      const isOver = row.over === true || row.after > row.before * (1 + DISK_LIMIT_PERCENT / 100);
      if (isOver) {
        if (hasReason(accepted, `disk:${name}`)) {
          acceptedLosses++;
        } else {
          problems.push(
            `disk "${name}" grew by +${pct.toFixed(2)}% (${row.before.toFixed(2)} -> ${row.after.toFixed(2)} MB, limit ${DISK_LIMIT_PERCENT}%) without accepted["disk:${name}"]`,
          );
        }
      }
    }
  }

  if (!isRecord(record.growth)) {
    problems.push(`${file} has no growth section; run bun bench/growth.ts --record`);
  } else {
    const growthObj = isRecord(record.growth.rows) ? record.growth.rows : {};
    for (const required of GROWTH_ROWS) {
      if (!(required in growthObj)) {
        problems.push(`${file} growth.rows is missing required row "${required}"`);
      }
    }
    for (const [name, row] of Object.entries(growthObj)) {
      checkedRows++;
      if (!isRecord(row) || !validPositive(row.before) || !validPositive(row.after)) {
        problems.push(`growth.rows["${name}"] has invalid before/after values`);
        continue;
      }
      const ratio = row.after / row.before;
      const reported =
        typeof row.growth === "number" && Number.isFinite(row.growth) ? row.growth : ratio;
      const effective = Math.max(ratio, reported);
      const expectedLimit = GROWTH_LIMITS[name];
      const rowLimit =
        typeof row.limit === "number" && Number.isFinite(row.limit) ? row.limit : null;
      const effectiveLimit =
        expectedLimit !== undefined && rowLimit !== null
          ? Math.min(expectedLimit, rowLimit)
          : (expectedLimit ?? rowLimit);
      const isOver = row.over === true || (effectiveLimit !== null && effective > effectiveLimit);
      if (isOver) {
        if (hasReason(accepted, `growth:${name}`)) {
          acceptedLosses++;
        } else {
          problems.push(
            `growth "${name}" scaled ${effective.toFixed(2)}x (${row.before.toFixed(5)} -> ${row.after.toFixed(5)} ms, limit ${String(effectiveLimit)}x) without accepted["growth:${name}"]`,
          );
        }
      }
    }
  }

  if (problems.length > 0) {
    return {
      ok: false,
      message: `last-release comparison for ${rawVersion} against ${prevTag} failed:\n${problems.map((p) => `- ${p}`).join("\n")}`,
      problems,
    };
  }
  const suffix = acceptedLosses > 0 ? ` (${acceptedLosses} accepted loss(es))` : "";
  return {
    ok: true,
    message: `last-release comparison verified for ${rawVersion} against ${prevTag}: ${checkedRows} rows checked${suffix}`,
    problems: [],
  };
}

/** What keeps the version of HEAD from being released in the times, memory, sizes and builds that were measured. */
export function checkReleaseMetrics(root: string, file = METRICS_FILE): string[] {
  const version = `v${packageVersion(root)}`;
  const previous = previousReleaseTag(root, version);
  if (!previous) {
    return [];
  }
  const metrics = JSON.parse(fs.readFileSync(path.resolve(root, file), "utf8"));
  const problems = problemsOf(metrics, previous, version);
  if (
    !isRecord(metrics.inputs) ||
    !inputsEqual(metrics.inputs as never, currentReleaseInputs(root))
  ) {
    problems.push("was measured with another version of the code");
  }
  return problems.map((problem) => `${file}: ${problem}`);
}

if (import.meta.main) {
  const root = path.resolve(import.meta.dir, "..");
  const versionArg = process.argv[2];
  const result = checkLastRelease(root, versionArg);
  if (result.ok) {
    console.log(result.message);
  } else {
    console.error(result.message);
    process.exit(1);
  }
  const problems = checkReleaseMetrics(root);
  if (problems.length > 0) {
    console.error(problems.join("\n"));
    process.exit(1);
  }
}

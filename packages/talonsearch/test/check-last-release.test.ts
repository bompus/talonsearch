import { afterAll, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import {
  checkLastRelease,
  currentReleaseInputs,
  DISK_ROWS,
  GROWTH_LIMITS,
  GROWTH_ROWS,
  INSTRUCTION_ROWS,
  LAST_RELEASE_FILE,
  MEMORY_ROWS,
  recordLastReleaseSection,
  verifyRecordLibraries,
  type CountRow,
  type GrowthRow,
} from "../../../scripts/check-last-release.ts";
import { withoutGitVariables } from "../../../scripts/git-env.ts";

const ROOT = path.resolve(import.meta.dir, "../../..");
const tempDirs: string[] = [];

afterAll(() => {
  for (const dir of tempDirs) {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

function makeRepo(version = "0.2.0"): {
  dir: string;
  git: (...args: string[]) => string;
} {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_last_rel_"));
  tempDirs.push(dir);
  fs.mkdirSync(path.join(dir, "crates"), { recursive: true });
  fs.mkdirSync(path.join(dir, "native"), { recursive: true });
  fs.mkdirSync(path.join(dir, "packages/talonsearch"), { recursive: true });
  fs.mkdirSync(path.join(dir, "scripts"), { recursive: true });
  fs.mkdirSync(path.join(dir, "bench/results"), { recursive: true });
  fs.writeFileSync(path.join(dir, "Cargo.toml"), '[workspace]\nmembers = ["crates"]\n');
  fs.writeFileSync(path.join(dir, "Cargo.lock"), "version = 4\n");
  fs.writeFileSync(path.join(dir, "crates/lib.rs"), "pub fn ok() {}\n");
  fs.writeFileSync(path.join(dir, "native/lib.c"), "int ok(void) { return 0; }\n");
  fs.writeFileSync(path.join(dir, "bench/count.ts"), "// count workload\n");
  fs.writeFileSync(path.join(dir, "bench/growth.ts"), "// growth workload\n");
  fs.writeFileSync(path.join(dir, "bench/corpus.ts"), "// corpus workload\n");
  fs.writeFileSync(path.join(dir, "bench/measure.ts"), "// measure helper\n");
  fs.writeFileSync(path.join(dir, "bench/results/latest.json"), "{}\n");
  fs.writeFileSync(
    path.join(dir, "packages/talonsearch/package.json"),
    `${JSON.stringify({ name: "talonsearch", version }, null, 2)}\n`,
  );
  fs.cpSync(path.join(ROOT, "scripts/git-env.ts"), path.join(dir, "scripts/git-env.ts"));
  fs.cpSync(
    path.join(ROOT, "scripts/check-last-release.ts"),
    path.join(dir, "scripts/check-last-release.ts"),
  );
  fs.cpSync(path.join(ROOT, "bench/release-rows.ts"), path.join(dir, "bench/release-rows.ts"));

  const author = ["-c", "user.name=test", "-c", "user.email=test@example.com"];
  const git = (...args: string[]) => {
    const run = spawnSync("git", [...author, ...args], {
      cwd: dir,
      env: withoutGitVariables(process.env),
      encoding: "utf8",
    });
    expect(run.status, `git ${args.join(" ")}\n${run.stdout}${run.stderr}`).toBe(0);
    return run.stdout.trim();
  };
  git("init", "-q");
  git("add", ".");
  git("commit", "-qm", "initial");
  return { dir, git };
}

function fullCountRows(): {
  instructions: Record<string, CountRow>;
  memoryMiB: Record<string, CountRow>;
  diskMB: Record<string, CountRow>;
} {
  const instructions: Record<string, CountRow> = {};
  for (const name of INSTRUCTION_ROWS) {
    instructions[name] = { before: 100_000, after: 100_200, changePercent: 0.2, over: false };
  }
  const memoryMiB: Record<string, CountRow> = {};
  for (const name of MEMORY_ROWS) {
    memoryMiB[name] = { before: 150.0, after: 152.0, changePercent: 1.333333, over: false };
  }
  const diskMB: Record<string, CountRow> = {};
  for (const name of DISK_ROWS) {
    diskMB[name] = { before: 35.0, after: 35.2, changePercent: 0.571429, over: false };
  }
  return { instructions, memoryMiB, diskMB };
}

function fullGrowthRows(): Record<string, GrowthRow> {
  const rows: Record<string, GrowthRow> = {};
  for (const name of GROWTH_ROWS) {
    const limit = GROWTH_LIMITS[name] ?? null;
    rows[name] = {
      before: 0.004004,
      after: 0.008007,
      growth: 0.008007 / 0.004004,
      limit,
      over: false,
    };
  }
  return rows;
}

function recordClean(dir: string) {
  const { instructions, memoryMiB, diskMB } = fullCountRows();
  recordLastReleaseSection(dir, {
    count: { limitPercent: 0.5, instructions, memoryMiB, diskMB },
  });
  recordLastReleaseSection(dir, {
    growth: { rows: fullGrowthRows() },
  });
}

test("passes on the first release and rejects mismatched requested versions before skipping", () => {
  const { dir, git } = makeRepo("0.1.0");
  const res = checkLastRelease(dir, "v0.1.0");
  expect(res.ok).toBe(true);
  expect(res.message).toContain("first release");

  // Wrong version arg must fail instead of skipping.
  const mismatch = checkLastRelease(dir, "v9.9.9");
  expect(mismatch.ok).toBe(false);
  expect(mismatch.problems[0]).toContain("does not match");

  const cli = spawnSync(process.execPath, ["scripts/check-last-release.ts", "v0.1.0"], {
    cwd: dir,
    env: withoutGitVariables(process.env),
    encoding: "utf8",
  });
  expect(cli.status, cli.stderr).toBe(0);
  expect(cli.stdout).toContain("first release");

  // A 0.2.0 repo tagged v0.1.0 must reject passing v0.1.0 rather than skipping as a first release.
  git("tag", "v0.1.0");
  fs.writeFileSync(
    path.join(dir, "packages/talonsearch/package.json"),
    `${JSON.stringify({ name: "talonsearch", version: "0.2.0" }, null, 2)}\n`,
  );
  git("add", "packages/talonsearch/package.json");
  git("commit", "-qm", "bump to 0.2.0");
  const wrongArg = checkLastRelease(dir, "v0.1.0");
  expect(wrongArg.ok).toBe(false);
  expect(wrongArg.problems[0]).toContain("does not match");
});

test("fails instead of skipping on non-git or shallow repositories", () => {
  const plain = fs.mkdtempSync(path.join(os.tmpdir(), "talon_nogit_"));
  tempDirs.push(plain);
  fs.mkdirSync(path.join(plain, "packages/talonsearch"), { recursive: true });
  fs.writeFileSync(
    path.join(plain, "packages/talonsearch/package.json"),
    JSON.stringify({ name: "talonsearch", version: "0.2.0" }),
  );
  const noGit = checkLastRelease(plain, "v0.2.0");
  expect(noGit.ok).toBe(false);
  expect(noGit.problems[0]).toContain("previous release tag");

  const { dir: upstream, git } = makeRepo("0.2.0");
  git("tag", "v0.1.0");
  fs.writeFileSync(path.join(upstream, "crates/lib.rs"), "pub fn ok() -> i32 { 2 }\n");
  git("add", "crates/lib.rs");
  git("commit", "-qm", "second");
  const shallow = fs.mkdtempSync(path.join(os.tmpdir(), "talon_shallow_"));
  tempDirs.push(shallow);
  const clone = spawnSync("git", ["clone", "--quiet", "--depth=1", `file://${upstream}`, shallow], {
    env: withoutGitVariables(process.env),
    encoding: "utf8",
  });
  expect(clone.status, clone.stderr).toBe(0);
  const shallowRes = checkLastRelease(shallow, "v0.2.0");
  expect(shallowRes.ok).toBe(false);
  expect(shallowRes.problems[0]).toContain("shallow");
});

test("requires all rows, clean inputs, and invalidates on Cargo.lock or workload edits", () => {
  const { dir, git } = makeRepo("0.2.0");
  git("tag", "v0.1.0");

  // Missing file fails.
  const missing = checkLastRelease(dir, "v0.2.0");
  expect(missing.ok).toBe(false);
  expect(missing.problems[0]).toContain("missing");

  // Clean saved comparison with unrounded boundary values passes (0.004004 -> 0.008007 = 1.99975x <= 2x).
  recordClean(dir);
  const clean = checkLastRelease(dir, "v0.2.0");
  expect(clean.ok, clean.message).toBe(true);
  expect(clean.message).toContain("49 rows checked");

  // Amending only generated bench/results/latest.json preserves validity.
  fs.writeFileSync(path.join(dir, "bench/results/latest.json"), '{"updated":true}\n');
  git("add", "bench/results/latest.json");
  git("commit", "-qm", "update generated bench results");
  expect(checkLastRelease(dir, "v0.2.0").ok).toBe(true);

  // Recording with dirty engine source or relaxed limit fails without overwriting the existing record.
  const file = path.join(dir, LAST_RELEASE_FILE);
  const beforeDirty = fs.readFileSync(file, "utf8");
  fs.writeFileSync(path.join(dir, "crates/lib.rs"), "pub fn ok() -> i32 { 99 }\n");
  expect(() => recordClean(dir)).toThrow(/uncommitted build inputs/);
  expect(fs.readFileSync(file, "utf8")).toBe(beforeDirty);
  git("checkout", "--", "crates/lib.rs");

  const { instructions, memoryMiB, diskMB } = fullCountRows();
  expect(() =>
    recordLastReleaseSection(dir, { count: { limitPercent: 2, instructions, memoryMiB, diskMB } }),
  ).toThrow(/limitPercent/);
  expect(() =>
    recordLastReleaseSection(dir, {
      count: { limitPercent: Infinity, instructions, memoryMiB, diskMB },
    }),
  ).toThrow(/limitPercent/);
  expect(fs.readFileSync(file, "utf8")).toBe(beforeDirty);

  // Omitting one row in each section fails.
  const original = JSON.parse(fs.readFileSync(file, "utf8"));
  for (const [label, mutate] of [
    ["instructions", (d: typeof original) => delete d.count.instructions["phrase"]],
    ["memory", (d: typeof original) => delete d.count.memoryMiB["import"]],
    ["disk", (d: typeof original) => delete d.count.diskMB["corpus"]],
    ["growth", (d: typeof original) => delete d.growth.rows["phrase"]],
  ] as const) {
    const copy = structuredClone(original);
    mutate(copy);
    fs.writeFileSync(file, `${JSON.stringify(copy, null, 2)}\n`);
    const omitted = checkLastRelease(dir, "v0.2.0");
    expect(omitted.ok, `omitting ${label} row must fail`).toBe(false);
    expect(omitted.problems.some((p) => p.includes("missing required row"))).toBe(true);
  }
  fs.writeFileSync(file, `${JSON.stringify(original, null, 2)}\n`);

  // Changing a benchmark workload invalidates the saved record.
  const beforeWorkload = currentReleaseInputs(dir);
  fs.writeFileSync(path.join(dir, "bench/growth.ts"), "// changed query\n");
  git("add", "bench/growth.ts");
  git("commit", "-qm", "edit growth workload");
  const staleWorkload = checkLastRelease(dir, "v0.2.0");
  expect(staleWorkload.ok).toBe(false);
  expect(staleWorkload.problems.some((p) => p.includes("build inputs"))).toBe(true);

  // Saving earlier measurements after a mid-benchmark commit refuses without replacing the file.
  const savedBeforeMidCommit = fs.readFileSync(file, "utf8");
  expect(() =>
    recordLastReleaseSection(
      dir,
      { growth: { rows: fullGrowthRows() } },
      { expectedInputs: beforeWorkload },
    ),
  ).toThrow(/changed while the benchmark was running/);
  expect(fs.readFileSync(file, "utf8")).toBe(savedBeforeMidCommit);

  // Re-recording on current HEAD passes, then a Cargo.lock-only commit invalidates it.
  recordClean(dir);
  expect(checkLastRelease(dir, "v0.2.0").ok).toBe(true);
  fs.writeFileSync(path.join(dir, "Cargo.lock"), "version = 4\n# updated dependency\n");
  git("add", "Cargo.lock");
  git("commit", "-qm", "update lockfile");
  const staleLock = checkLastRelease(dir, "v0.2.0");
  expect(staleLock.ok).toBe(false);
  expect(staleLock.problems.some((p) => p.includes("build inputs"))).toBe(true);
});

test("verifies native library build identities and zstd backend before recording", () => {
  const { dir, git } = makeRepo("0.1.0");
  const prevSha = git("rev-parse", "HEAD");
  git("tag", "v0.1.0");
  fs.writeFileSync(
    path.join(dir, "packages/talonsearch/package.json"),
    `${JSON.stringify({ name: "talonsearch", version: "0.2.0" }, null, 2)}\n`,
  );
  git("add", "packages/talonsearch/package.json");
  git("commit", "-qm", "bump to 0.2.0");
  const headSha = git("rev-parse", "HEAD");

  // Matching candidate + previous library with Bun zstd on linux-x64 succeeds.
  const ok = verifyRecordLibraries(
    dir,
    { version: "0.2.0", git_sha: headSha.slice(0, 12), zstd: "bun" },
    { version: "0.1.0", git_sha: prevSha.slice(0, 12), zstd: "bun" },
    { platform: "linux", arch: "x64" },
  );
  expect(ok.previousTag).toBe("v0.1.0");

  // Wrong zstd backend on linux-x64 fails.
  expect(() =>
    verifyRecordLibraries(
      dir,
      { version: "0.2.0", git_sha: headSha.slice(0, 12), zstd: "c" },
      { version: "0.1.0", git_sha: prevSha.slice(0, 12), zstd: "bun" },
      { platform: "linux", arch: "x64" },
    ),
  ).toThrow(/expected 'bun'/);

  // Candidate supplied as the older library is rejected.
  expect(() =>
    verifyRecordLibraries(
      dir,
      { version: "0.2.0", git_sha: headSha.slice(0, 12), zstd: "bun" },
      { version: "0.2.0", git_sha: headSha.slice(0, 12), zstd: "bun" },
      { platform: "linux", arch: "x64" },
    ),
  ).toThrow(/previous library reports/);

  // Older library supplied as candidate for growth is rejected.
  expect(() =>
    verifyRecordLibraries(
      dir,
      { version: "0.1.0", git_sha: prevSha.slice(0, 12), zstd: "bun" },
      undefined,
      { platform: "linux", arch: "x64" },
    ),
  ).toThrow(/candidate library reports/);
});

test("requires metric-qualified accepted keys so one waiver cannot cover two regressions", () => {
  const { dir, git } = makeRepo("0.2.0");
  git("tag", "v0.1.0");

  const { instructions, memoryMiB, diskMB } = fullCountRows();
  // Even if over were hand-edited to false, checkLastRelease recomputes the limit.
  instructions["phrase"] = { before: 100_000, after: 102_000, changePercent: 2.0, over: false };
  memoryMiB["import"] = { before: 100.0, after: 112.0, changePercent: 12.0, over: true };
  const growthRows = fullGrowthRows();
  growthRows["phrase"] = { before: 0.004, after: 0.012, growth: 3.0, limit: 2, over: true };

  recordLastReleaseSection(dir, {
    count: { limitPercent: 0.5, instructions, memoryMiB, diskMB },
  });
  recordLastReleaseSection(dir, {
    growth: { rows: growthRows },
  });

  const failed = checkLastRelease(dir, "v0.2.0");
  expect(failed.ok).toBe(false);
  expect(failed.problems.length).toBe(3);

  // Bare "phrase" or only "instructions:phrase" must NOT waive "growth:phrase".
  const file = path.join(dir, LAST_RELEASE_FILE);
  const parsed = JSON.parse(fs.readFileSync(file, "utf8"));
  parsed.accepted = {
    phrase: "bare key must not waive both instruction and growth regressions",
    "instructions:phrase": "accepted for exact phrase tie-breaker in v0.2.0",
    "memory:import": "accepted for buffered reader safety fix in v0.2.0",
  };
  fs.writeFileSync(file, `${JSON.stringify(parsed, null, 2)}\n`);
  const partial = checkLastRelease(dir, "v0.2.0");
  expect(partial.ok).toBe(false);
  expect(partial.problems.length).toBe(1);
  expect(partial.problems[0]).toContain('accepted["growth:phrase"]');

  // Adding the qualified growth key passes.
  parsed.accepted["growth:phrase"] = "accepted phrase growth while migrating index layout";
  fs.writeFileSync(file, `${JSON.stringify(parsed, null, 2)}\n`);
  const passed = checkLastRelease(dir, "v0.2.0");
  expect(passed.ok, passed.message).toBe(true);
  expect(passed.message).toContain("3 accepted loss(es)");
});

test("disk rows fail over the 2% ceiling without a disk:-qualified accepted entry", () => {
  const { dir, git } = makeRepo("0.2.0");
  git("tag", "v0.1.0");
  const { instructions, memoryMiB, diskMB } = fullCountRows();

  // Exactly +2% meets the ceiling.
  diskMB["corpus"] = { before: 100.0, after: 102.0, changePercent: 2.0, over: false };
  recordLastReleaseSection(dir, {
    count: { limitPercent: 0.5, instructions, memoryMiB, diskMB },
  });
  recordLastReleaseSection(dir, { growth: { rows: fullGrowthRows() } });
  expect(checkLastRelease(dir, "v0.2.0").ok).toBe(true);

  // Over the ceiling (even with over hand-edited to false) fails without accepted["disk:corpus"].
  const file = path.join(dir, LAST_RELEASE_FILE);
  const parsed = JSON.parse(fs.readFileSync(file, "utf8"));
  parsed.count.diskMB["corpus"] = { before: 100.0, after: 103.0, changePercent: 3.0, over: false };
  parsed.accepted = { "instructions:corpus": "wrong metric must not waive a disk regression" };
  fs.writeFileSync(file, `${JSON.stringify(parsed, null, 2)}\n`);
  const failed = checkLastRelease(dir, "v0.2.0");
  expect(failed.ok).toBe(false);
  expect(failed.problems.some((p) => p.includes('disk "corpus"'))).toBe(true);
  expect(failed.problems.some((p) => p.includes('accepted["disk:corpus"]'))).toBe(true);

  // The qualified accepted entry waives it as one accepted loss.
  parsed.accepted["disk:corpus"] = "accepted corpus growth for the new segment layout";
  fs.writeFileSync(file, `${JSON.stringify(parsed, null, 2)}\n`);
  const passed = checkLastRelease(dir, "v0.2.0");
  expect(passed.ok, passed.message).toBe(true);
  expect(passed.message).toContain("1 accepted loss(es)");

  // Recording a count section without disk rows is refused.
  expect(() =>
    recordLastReleaseSection(dir, { count: { limitPercent: 0.5, instructions, memoryMiB } }),
  ).toThrow(/missing disk row "corpus"/);
});

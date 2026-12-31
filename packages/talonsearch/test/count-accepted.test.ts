import { describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import {
  assertMatchingZstd,
  isOverDisk,
  isOverMemory,
  isOverPercent,
  parseAcceptedLimits,
} from "../../../bench/count.ts";
import { cachedBaseMatches } from "../../../bench/count-ci.ts";

const root = path.resolve(import.meta.dir, "../../..");

describe("bench/count-accepted.json and parseAcceptedLimits", () => {
  test("repository bench/count-accepted.json is valid for its base and every accepted ref", () => {
    const file = path.join(root, "bench/count-accepted.json");
    const raw = JSON.parse(fs.readFileSync(file, "utf8")) as {
      base?: unknown;
      accepted?: Record<string, unknown>;
    };
    expect(typeof raw.base).toBe("string");
    expect((raw.base as string).length).toBe(40);
    // Must allow valid active waivers under raw.base without failing the test suite.
    expect(() => parseAcceptedLimits(raw, raw.base as string, file)).not.toThrow();
    for (const ref of Object.keys(raw.accepted ?? {})) {
      expect(() => parseAcceptedLimits(raw, ref, file)).not.toThrow();
    }
  });

  test("parses valid instruction and memory ceilings for the active base ref only", () => {
    const raw = {
      base: "0123456789abcdef0123456789abcdef01234567",
      accepted: {
        "v0.1.0": {
          "instructions:one word": 1.2,
          "memory:import": 7.5,
          "disk:corpus": 3.5,
        },
        "v0.0.9": {
          "instructions:not a real row": 99,
        },
      },
    };
    expect(parseAcceptedLimits(raw, "v0.1.0", "test.json")).toEqual({
      instructions: { "one word": 1.2 },
      memory: { import: 7.5 },
      disk: { corpus: 3.5 },
    });
    expect(parseAcceptedLimits(raw, "v0.2.0", "test.json")).toEqual({
      instructions: {},
      memory: {},
      disk: {},
    });
  });

  test("rejects unknown rows, missing prefixes, and negative ceilings", () => {
    expect(() =>
      parseAcceptedLimits(
        { accepted: { "v0.1.0": { "instructions:no such row": 1 } } },
        "v0.1.0",
        "test.json",
      ),
    ).toThrow(/unknown instruction row/);
    expect(() =>
      parseAcceptedLimits(
        { accepted: { "v0.1.0": { "memory:no such row": 6 } } },
        "v0.1.0",
        "test.json",
      ),
    ).toThrow(/unknown memory row/);
    expect(() =>
      parseAcceptedLimits({ accepted: { "v0.1.0": { "one word": 1 } } }, "v0.1.0", "test.json"),
    ).toThrow(/must start with/);
    expect(() =>
      parseAcceptedLimits(
        { accepted: { "v0.1.0": { "disk:no such row": 6 } } },
        "v0.1.0",
        "test.json",
      ),
    ).toThrow(/unknown disk row/);
    expect(() =>
      parseAcceptedLimits(
        { accepted: { "v0.1.0": { "instructions:one word": -1 } } },
        "v0.1.0",
        "test.json",
      ),
    ).toThrow(/non-negative number/);
  });

  test("isOverPercent and isOverMemory handle exact boundaries without floating-point rejection", () => {
    // 1.2% of 10,000 is 120: 10,120 meets the ceiling, 10,121 exceeds it.
    expect(isOverPercent(10_000, 10_119, 1.2)).toBe(false);
    expect(isOverPercent(10_000, 10_120, 1.2)).toBe(false);
    expect(isOverPercent(10_000, 10_121, 1.2)).toBe(true);

    // 15% of 100 MiB is 115 MiB: exact 115 meets the ceiling, +1 KiB exceeds it.
    const fifteen = { instructions: {}, memory: { import: 15 }, disk: {} };
    expect(isOverMemory(100, 115, "import", fifteen)).toBe(false);
    expect(isOverMemory(100, 115 + 1 / 1024, "import", fifteen)).toBe(true);

    const tight = { instructions: {}, memory: { import: 3 }, disk: {} };
    const relaxed = { instructions: {}, memory: { import: 7.5 }, disk: {} };
    expect(isOverMemory(200, 208, "import", tight)).toBe(true);
    expect(isOverMemory(200, 212, "import", relaxed)).toBe(false);
    expect(isOverMemory(200, 216, "import", relaxed)).toBe(true);
    // Floor of 4 MiB still applies.
    expect(isOverMemory(50, 53, "import", tight)).toBe(false);
    // Unlisted rows fall back to the default 5% + 4 MiB rule.
    expect(isOverMemory(200, 208, "searches", tight)).toBe(false);
    expect(isOverMemory(200, 211, "searches", tight)).toBe(true);

    // Disk: exact +2% meets the default ceiling; an accepted percent replaces it.
    expect(isOverDisk(100, 102, "corpus")).toBe(false);
    expect(isOverDisk(100, 102.01, "corpus")).toBe(true);
    const diskWaiver = { instructions: {}, memory: {}, disk: { corpus: 12 } };
    expect(isOverDisk(100, 110, "corpus", diskWaiver)).toBe(false);
    expect(isOverDisk(100, 113, "corpus", diskWaiver)).toBe(true);
  });

  test("cachedBaseMatches rejects unverified or tampered libraries", () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "talon-cache-test-"));
    try {
      const fake = path.join(tmp, "base.so");
      fs.writeFileSync(fake, "not a release artifact");
      // Missing sidecar metadata must fail (e.g., a quick build passed directly).
      expect(cachedBaseMatches(fake, "0123456789abcdef", "c")).toBe(false);
      // Mismatched profile or digest must fail.
      fs.writeFileSync(
        `${fake}.meta.json`,
        JSON.stringify({ git_sha: "0123456789ab", zstd: "c", profile: "quick", sha256: "00" }),
      );
      expect(cachedBaseMatches(fake, "0123456789abcdef", "c")).toBe(false);
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });

  test("CLI rejects --record with --no-build or --lib, and rejects missing option values", () => {
    const run = (script: string, args: string[]) =>
      spawnSync(process.execPath, [path.join(root, script), ...args], {
        cwd: root,
        encoding: "utf8",
      });
    const noBuild = run("bench/count.ts", ["older.so", "--record", "--no-build"]);
    expect(noBuild.status).not.toBe(0);
    expect(noBuild.stderr).toContain("--record cannot be combined with --no-build or --lib");

    const withLib = run("bench/count.ts", ["older.so", "--record", "--lib", "head.so"]);
    expect(withLib.status).not.toBe(0);
    expect(withLib.stderr).toContain("--record cannot be combined with --no-build or --lib");

    const mismatchWithRecord = run("bench/count.ts", [
      "older.so",
      "--record",
      "--allow-zstd-mismatch",
    ]);
    expect(mismatchWithRecord.status).not.toBe(0);
    expect(mismatchWithRecord.stderr).toContain(
      "--record cannot be combined with --allow-zstd-mismatch",
    );

    expect(() => assertMatchingZstd({ zstd: "bun" }, { zstd: "bun" })).not.toThrow();
    expect(() => assertMatchingZstd({ zstd: "bun" }, { zstd: "c" })).toThrow("zstd mismatch");
    expect(() => assertMatchingZstd({ zstd: "bun" }, { zstd: "c" }, true)).not.toThrow();

    const missingLib = run("bench/count.ts", ["older.so", "--no-build", "--lib"]);
    expect(missingLib.status).not.toBe(0);
    expect(missingLib.stderr).toContain("--lib requires a value");

    const missingLimit = run("bench/count-ci.ts", ["--limit"]);
    expect(missingLimit.status).not.toBe(0);
    expect(missingLimit.stderr).toContain("--limit requires a value");

    const seedNoPath = spawnSync(
      process.execPath,
      [path.join(root, "bench/count-ci.ts"), "--seed-base"],
      {
        cwd: root,
        encoding: "utf8",
        env: { ...process.env, TALONSEARCH_COUNT_BASE_LIB: "" },
      },
    );
    expect(seedNoPath.status).not.toBe(0);
    expect(seedNoPath.stderr).toContain(
      "--seed-base requires --base-lib or TALONSEARCH_COUNT_BASE_LIB",
    );

    const seedWithLimit = run("bench/count-ci.ts", [
      "--seed-base",
      "--base-lib",
      "/tmp/base.so",
      "--limit",
      "1",
    ]);
    expect(seedWithLimit.status).not.toBe(0);
    expect(seedWithLimit.stderr).toContain("--seed-base cannot be combined with --limit");
  });
});

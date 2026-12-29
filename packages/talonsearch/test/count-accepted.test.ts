import { describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { isOverMemory, parseAcceptedLimits } from "../../../bench/count.ts";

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
        },
        "v0.0.9": {
          "instructions:not a real row": 99,
        },
      },
    };
    expect(parseAcceptedLimits(raw, "v0.1.0", "test.json")).toEqual({
      instructions: { "one word": 1.2 },
      memory: { import: 7.5 },
    });
    expect(parseAcceptedLimits(raw, "v0.2.0", "test.json")).toEqual({
      instructions: {},
      memory: {},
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
        { accepted: { "v0.1.0": { "instructions:one word": -1 } } },
        "v0.1.0",
        "test.json",
      ),
    ).toThrow(/non-negative number/);
  });

  test("isOverMemory applies row-specific ceilings consistently for confirmation and verdict", () => {
    const tight = { instructions: {}, memory: { import: 3 } };
    const relaxed = { instructions: {}, memory: { import: 7.5 } };
    expect(isOverMemory(200, 208, "import", tight)).toBe(true);
    expect(isOverMemory(200, 212, "import", relaxed)).toBe(false);
    expect(isOverMemory(200, 216, "import", relaxed)).toBe(true);
    // Floor of 4 MiB still applies.
    expect(isOverMemory(50, 53, "import", tight)).toBe(false);
    // Unlisted rows fall back to the default 5% + 4 MiB rule.
    expect(isOverMemory(200, 208, "searches", tight)).toBe(false);
    expect(isOverMemory(200, 211, "searches", tight)).toBe(true);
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

    const missingLib = run("bench/count.ts", ["older.so", "--no-build", "--lib"]);
    expect(missingLib.status).not.toBe(0);
    expect(missingLib.stderr).toContain("--lib requires a value");

    const missingLimit = run("bench/count-ci.ts", ["--limit"]);
    expect(missingLimit.status).not.toBe(0);
    expect(missingLimit.stderr).toContain("--limit requires a value");
  });
});

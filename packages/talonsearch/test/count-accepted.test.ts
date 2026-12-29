import { describe, expect, test } from "bun:test";
import fs from "node:fs";
import path from "node:path";
import { parseAcceptedLimits } from "../../../bench/count.ts";

describe("bench/count-accepted.json and parseAcceptedLimits", () => {
  test("repository bench/count-accepted.json is valid", () => {
    const file = path.resolve(import.meta.dir, "../../../bench/count-accepted.json");
    const raw = JSON.parse(fs.readFileSync(file, "utf8")) as { base?: unknown };
    expect(typeof raw.base).toBe("string");
    expect((raw.base as string).length).toBe(40);
    expect(parseAcceptedLimits(raw, raw.base as string, file)).toEqual({
      instructions: {},
      memory: {},
    });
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
});

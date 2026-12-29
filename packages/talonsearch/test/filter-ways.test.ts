import { expect, spyOn, test } from "bun:test";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import * as bun from "../src/native-bun.ts";
import * as native from "../src/native.ts";
import { checkFilterWays } from "./filter-ways.mjs";

// Node.js does the same in scripts/test-node-napi.mjs.
for (const [name, { TalonNativeIndex }] of Object.entries({ native, bun })) {
  test(`${name}: a filter means the same with JSON and without`, () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_filter_ways_"));
    try {
      checkFilterWays(TalonNativeIndex, dir, {});
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  test(`${name}: a search that failed is not run again`, () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_failed_once_"));
    const index = TalonNativeIndex.openOrCreate(dir);
    try {
      const body = `tea ${"mug ".repeat(500)}`;
      index.upsert(Array.from({ length: 6000 }, (_, i) => ({ id: i + 1, body })));
      const parsed = spyOn(JSON, "parse");
      const slow = () => index.search(`"${"mug ".repeat(200)}tea"~32`);
      expect(slow).toThrow(expect.objectContaining({ code: "search_timeout" }));
      expect(() => index.search(`"${"mug ".repeat(257)}"`)).toThrow("the most is 256");
      // Each error has come as JSON, and nothing else has.
      expect(parsed).toHaveBeenCalledTimes(2);
      parsed.mockRestore();
    } finally {
      index.close();
      fs.rmSync(dir, { recursive: true, force: true });
    }
  }, 30_000);
}

import { describe, expect, test } from "bun:test";
import type { Arm } from "./arm.ts";
import { type Measures, measureIn } from "./measure.ts";

(globalThis as unknown as { window?: unknown }).window = globalThis;
const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

describe("measureIn fill timing", () => {
  test("payload() runs after the timed fill(), never during it", async () => {
    const originalFetch = globalThis.fetch;
    globalThis.fetch = (async () =>
      new Response("[]", {
        headers: { "content-type": "application/json" },
      })) as unknown as typeof fetch;
    try {
      const calls: string[] = [];
      let filled = false;
      const arm: Arm = {
        async create() {},
        async fill() {
          calls.push("fill");
          await sleep(20);
          filled = true;
        },
        async reopen() {},
        async search() {
          return { ids: [] };
        },
        async count() {
          return 0;
        },
        async payload() {
          calls.push("payload");
          if (!filled) {
            throw new Error("payload() during fill()");
          }
          await sleep(40);
          return new Uint8Array([1, 2, 3]);
        },
      };
      measureIn(arm);
      const filledResult = await (globalThis as unknown as { measures: Measures }).measures.fill();
      expect(calls.filter((call) => call === "payload")).toHaveLength(1);
      expect(calls.indexOf("payload")).toBeGreaterThan(calls.lastIndexOf("fill"));
      // The 40 ms payload work is reporting, not indexing: it stays out of Fill.
      expect(filledResult.fill).toBeLessThan(40);
      expect(Buffer.from(filledResult.payload ?? "", "base64")).toEqual(Buffer.from([1, 2, 3]));
    } finally {
      globalThis.fetch = originalFetch;
    }
  });
});

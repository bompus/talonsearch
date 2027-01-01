import { expect, test } from "bun:test";
import { compare, newReasons } from "../../../scripts/wasm-size.ts";

const size = (brotli: number) => ({ brotli, gzip: 0, raw: 0 });

test("names the engines that changed by more than the limit, which itself is allowed", () => {
  for (const percent of [0, 1]) {
    const limit = 5_000 * percent;
    const after = (change: number) => {
      const { grew, shrank } = compare(
        { a: size(500_000) },
        { a: size(500_000 + change) },
        percent,
      );
      return [grew.length, shrank.length];
    };
    expect(after(limit)).toEqual([0, 0]);
    expect(after(limit + 1)).toEqual([1, 0]);
    expect(after(-limit)).toEqual([0, 0]);
    expect(after(-limit - 1)).toEqual([0, 1]);
  }
  const { lines } = compare({ a: size(1000) }, { a: size(900), b: size(5000) }, 1);
  expect(lines.slice(2)).toEqual(["| a | 1.0 | 0.9 | -10.00% |", "| b | | 4.9 | new |"]);
});

test("lists a reason again when it came again", () => {
  const a = { date: "2027-01-01", engines: ["a"], why: "a larger table" };
  const b = { ...a, why: "a new language" };
  expect(newReasons([a], [a])).toEqual([]);
  expect(newReasons([a], [a, a])).toEqual([a]);
  expect(newReasons([a], [b])).toEqual([b]);
});

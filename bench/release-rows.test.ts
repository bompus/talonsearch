import { expect, test } from "bun:test";
import { changeOf, KINDS, middleOf, problemsOf, type Row, withRuns } from "./release-rows.ts";

const row = (before: number[], after: number[], more: Partial<Row> = {}): Row => ({
  name: "search",
  kind: "time",
  unit: "ms",
  better: "lower",
  before,
  after,
  ...more,
});
const problems = (...rows: Row[]) => {
  const others = KINDS.map((kind) => row([1], [1], { name: "other", kind }));
  const metrics = { previous: "v1.0.0", commit: "", rows: [...others, ...rows] };
  return problemsOf(metrics, "v1.0.0", "v1.1.0");
};

test("a change is the middle of the pairs of runs", () => {
  expect(middleOf([4, 1, 3, 2])).toBe(2.5);
  // The machine got slower during the runs, and both versions with it.
  expect(changeOf(row([10, 20, 40], [11, 22, 44]))).toBeCloseTo(10);
});

test("a worse row needs an approval for this version", () => {
  expect(problems(row([10, 10], [10.2, 10.2]))).toEqual([]);
  expect(problems(row([10, 10], [11, 11]))).toHaveLength(1);
  const approved = (version: string) => `approved-by-owner (a decision): fine for ${version}`;
  expect(problems(row([10], [11], { accepted: approved("v1.1.0") }))).toEqual([]);
  expect(problems(row([10], [11], { accepted: approved("v1.0.0") }))).toHaveLength(1);
  expect(problems(row([10], [11], { accepted: "v1.1.0 is slower" }))).toHaveLength(1);
  // Of a rate, less is worse.
  expect(problems(row([10], [11], { better: "higher" }))).toEqual([]);
  expect(problems(row([10], [9], { better: "higher" }))).toHaveLength(1);
  // What the last release could not do has nothing to compare with.
  expect(problems(row([], [11]))).toEqual([]);
  expect(problems(row([10, 10], [10]))).toHaveLength(1);
});

test("a kind without a row, and another last release, are refused", () => {
  const metrics = { previous: "v0.9.0", commit: "", rows: [] };
  expect(problemsOf(metrics, "v1.0.0", "v1.1.0")).toHaveLength(1 + KINDS.length);
});

test("more runs are added to those of the file, and keep its approvals and other rows", () => {
  const saved = [
    row([1], [2], { accepted: "yes" }),
    row([5], [6], { name: "size", kind: "size", accepted: "also" }),
    row([7], [8], { name: "not measured again" }),
  ];
  const now = [row([3], [4]), row([5], [7], { name: "size", kind: "size" })];
  expect(withRuns(saved, now)).toEqual([
    row([1, 3], [2, 4], { accepted: "yes" }),
    row([7], [8], { name: "not measured again" }),
    row([5], [7], { name: "size", kind: "size", accepted: "also" }),
  ]);
});

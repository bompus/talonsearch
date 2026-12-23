import { expect, test } from "bun:test";
import { compareTable, interval, measure, type Results } from "./score.ts";
import { regularForms, typo } from "./spelling.ts";

test("measures of known rankings", () => {
  expect(measure("mrr10", [4, 2, null])).toBe(0.5);
  expect(measure("mrr10", [11])).toBe(0);
  expect(measure("recall10", [1, 11, null, 10])).toBe(0.5);
  expect(measure("recall100", [1, 11, null, 10])).toBe(0.75);
  expect(measure("ndcg10", [1, 2])).toBe(1);
  // One of two right documents, at rank 3: (1 / log2(4)) / (1 + 1 / log2(3)).
  expect(measure("ndcg10", [3, null])).toBeCloseTo(0.5 / (1 + 1 / Math.log2(3)), 10);
  expect(measure("ndcg10", [null])).toBe(0);
});

test("the interval is repeatable and as wide as theory says", () => {
  const values = Array.from({ length: 400 }, (_, i) => i % 2);
  const a = interval(values, "a");
  expect(interval(values, "a")).toEqual(a);
  // The standard error of 400 tosses of a coin is 0.025.
  expect(a.low).toBeCloseTo(0.5 - 1.96 * 0.025, 1);
  expect(a.high).toBeCloseTo(0.5 + 1.96 * 0.025, 1);
});

function results(ranks: (number | null)[], searches = "same"): Results {
  const answers = ranks.map((r, i) => ({ search: `s${i}`, ranks: { d: r }, first: [] }));
  const measures = { mrr10: { mean: 0, low: 0, high: 0 } };
  return {
    searches,
    library: { sha256: "", version: "" },
    rows: [{ collection: "c", kind: "k", measures, causes: {}, answers }],
  };
}

test("a comparison tells a change from noise and refuses other searches", () => {
  const half = Array.from({ length: 200 }, () => 2);
  expect(compareTable(results(half), results(half))).toContain("no clear change");
  expect(compareTable(results(half), results(half.map(() => 1)))).toContain("better");
  expect(compareTable(results(half), results(half.map(() => null)))).toContain("worse");
  // One gain and one loss in 200 searches.
  const mixed = half.map((r, i) => (i === 0 ? 1 : i === 1 ? null : r));
  expect(compareTable(results(half), results(mixed))).toContain("no clear change");
  expect(() => compareTable(results(half), results(half, "other"))).toThrow("different searches");
});

test("other spellings of a word", () => {
  const has = (word: string, ...forms: string[]) => {
    expect(regularForms(word)).toEqual(expect.arrayContaining(forms));
    forms.forEach((f) => expect(regularForms(f)).toContain(word));
  };
  has("policies", "policy");
  has("planned", "plan", "planning", "plans");
  has("measure", "measuring", "measured");
  has("rated", "rate", "rates", "rating");
  has("control", "controlled", "controls");
  has("process", "processes", "processed");
  has("visited", "visit");
  has("add", "added", "adding");
  has("cache", "caches", "cached");
  has("virus", "viruses");
  has("agree", "agreed", "agreeing");
  has("associate", "associated");
  has("singe", "singed");
  has("sing", "singing");
  // A rule that only looks at the letters takes these for one word.
  const apart = `rated rat|caring car|staring star|noting not|filed fil|pasted past|tenses tens|ranged rang|using us|
    united unit|evening even|creating creat|news new|assessed asses|discussed discus|pleased pleas|coming com|
    planed plan|guided guid|timing tim|scared scar|called cal|cases cas|leased leas|mining min|routed rout|severed severe|
    theses these|singed sing|rugged rug`;
  for (const pair of apart.split("|")) {
    const [a = "", b = ""] = pair.trim().split(" ");
    const [ofA, ofB] = [new Set([a, ...regularForms(a)]), [b, ...regularForms(b)]];
    expect([pair, ofB.filter((f) => ofA.has(f))]).toEqual([pair, []]);
  }
  expect(typo("nurse", "swapped", 1, 0)).toBe("nruse");
  expect(typo("nurse", "missing", 2, 0)).toBe("nuse");
  expect(typo("nurse", "doubled", 3, 0)).toBe("nursse");
  expect(typo("nurse", "neighbor", 4, 0)).toBe("nursw");
});

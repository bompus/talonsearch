// Measures of a ranking, their 95% intervals, and the comparison of two result files.
import { rngFor } from "./searches.ts";

export const MEASURES = ["mrr10", "recall10", "recall100", "ndcg10"] as const;
export type Measure = (typeof MEASURES)[number];

export interface Interval {
  mean: number;
  low: number;
  high: number;
}

/** What one search gave. Documents are named by the IDs of their data set. */
export interface Answer {
  search: string;
  customer?: string;
  /** Rank of each document that answers the search, or `null` when it is not in the first 100. */
  ranks: Record<string, number | null>;
  /** Rank of the first right document for the search before one word was changed. */
  unaltered?: number | null;
  first: string[];
}

export interface Row {
  collection: string;
  kind: string;
  measures: Partial<Record<Measure, Interval>>;
  /** MRR@10 of the searches before one word was changed. */
  unalteredMrr10?: number;
  /** Shares of the searches; see `causes` in run.ts. */
  causes: Record<string, number>;
  answers: Answer[];
}

export interface Results {
  /** SHA-256 over every search and its right documents. */
  searches: string;
  library: { sha256: string; version: string };
  rows: Row[];
}

const RESAMPLES = 2000;

export function measure(m: Measure, ranks: (number | null)[]): number {
  const found = ranks.filter((r) => r !== null).toSorted((a, b) => a - b);
  const within = (k: number) => found.filter((r) => r <= k);
  const gain = (rank: number) => 1 / Math.log2(rank + 1);
  const sum = (values: number[]) => values.reduce((a, b) => a + b, 0);
  switch (m) {
    case "mrr10":
      return found[0] !== undefined && found[0] <= 10 ? 1 / found[0] : 0;
    case "recall10":
      return within(10).length / ranks.length;
    case "recall100":
      return within(100).length / ranks.length;
    case "ndcg10": {
      const best = Array.from({ length: Math.min(10, ranks.length) }, (_, i) => gain(i + 1));
      return sum(within(10).map(gain)) / sum(best);
    }
  }
}

/**
 * The mean with a 95% bootstrap interval over the searches. With the differences of two builds on
 * the same searches as `values`, this is the paired bootstrap.
 */
export function interval(values: number[], name: string): Interval {
  const rng = rngFor(name);
  const n = values.length;
  const mean = values.reduce((a, b) => a + b, 0) / n;
  const means = new Float64Array(RESAMPLES);
  for (let r = 0; r < RESAMPLES; r++) {
    let sum = 0;
    for (let i = 0; i < n; i++) {
      sum += values[Math.floor(rng() * n)] ?? 0;
    }
    means[r] = sum / n;
  }
  means.sort();
  const at = (share: number) => means[Math.round(share * (RESAMPLES - 1))] ?? mean;
  return { mean, low: at(0.025), high: at(0.975) };
}

export function valuesOf(row: Row, m: Measure): number[] {
  return row.answers.map((a) => measure(m, Object.values(a.ranks)));
}

export function table(rows: string[][]): string {
  const widths = (rows[0] ?? []).map((_, i) => Math.max(...rows.map((r) => r[i]?.length ?? 0)));
  const line = (r: string[]) => `| ${r.map((c, i) => c.padEnd(widths[i] ?? 0)).join(" | ")} |`;
  const [head = [], ...rest] = rows;
  return [line(head), line(widths.map((w) => "-".repeat(w))), ...rest.map(line)].join("\n");
}

const show = (i: Interval | undefined) =>
  i ? `${i.mean.toFixed(3)} (${i.low.toFixed(3)}-${i.high.toFixed(3)})` : "";

export function resultTable(results: Results): string {
  return table([
    ["texts", "searches", "number", "MRR@10", "unaltered", "recall@10", "recall@100", "nDCG@10"],
    ...results.rows.map((r) => [
      r.collection,
      r.kind,
      String(r.answers.length),
      show(r.measures.mrr10),
      r.unalteredMrr10?.toFixed(3) ?? "",
      show(r.measures.recall10),
      show(r.measures.recall100),
      show(r.measures.ndcg10),
    ]),
  ]);
}

export function causeTable(results: Results): string {
  const names = [...new Set(results.rows.flatMap((r) => Object.keys(r.causes)))];
  return table([
    ["texts", "searches", ...names],
    ...results.rows.map((r) => [
      r.collection,
      r.kind,
      ...names.map((n) => {
        const share = r.causes[n];
        return share === undefined ? "" : `${(share * 100).toFixed(1)}%`;
      }),
    ]),
  ]);
}

/** Every measure of `after` against `before`, paired by search. */
export function compareTable(before: Results, after: Results): string {
  if (before.searches !== after.searches) {
    throw new Error("the two files are from different searches, so they cannot be compared");
  }
  const rows = before.rows.flatMap((b, i) => {
    const a = after.rows[i];
    if (a?.collection !== b.collection || a.kind !== b.kind) {
      throw new Error(`the second file has no ${b.collection} ${b.kind}`);
    }
    return MEASURES.filter((m) => b.measures[m]).map((m) => {
      const old = valuesOf(b, m);
      const now = valuesOf(a, m);
      const change = interval(
        now.map((v, s) => v - (old[s] ?? 0)),
        `${b.collection}/${b.kind}/${m}`,
      );
      const signed = (v: number) => `${v < 0 ? "" : "+"}${v.toFixed(3)}`;
      const verdict = change.low > 0 ? "better" : change.high < 0 ? "worse" : "no clear change";
      return [
        b.collection,
        b.kind,
        m,
        (b.measures[m]?.mean ?? 0).toFixed(3),
        (a.measures[m]?.mean ?? 0).toFixed(3),
        `${signed(change.mean)} (${signed(change.low)} to ${signed(change.high)})`,
        verdict,
      ];
    });
  });
  return table([["texts", "searches", "measure", "before", "after", "change", "verdict"], ...rows]);
}

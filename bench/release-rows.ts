// The rows of bench/results/release-metrics.json: how much each changed since the last release, and which got worse
// without the maintainer's approval. The charts, bench/release-metrics.ts and scripts/check-last-release.ts use it.

/** The change in percent that counts. Times, memory and builds vary from run to run, sizes do not. */
const LIMITS = { time: 3, memory: 3, size: 0.5, build: 10, rebuild: 10 } as const;
export type Kind = keyof typeof LIMITS;
export const KINDS = Object.keys(LIMITS) as Kind[];

export interface Row {
  name: string;
  kind: Kind;
  unit: string;
  /** "higher" for rates. */
  better: "lower" | "higher";
  /** One value for each run. The versions took turns, so those at the same place ran side by side. */
  before: number[];
  after: number[];
  /** Why a worse row may ship: `approved-by-owner (<decision>): <reason>`, which names the version. */
  accepted?: string;
}
export interface ReleaseMetrics {
  /** The tag of the last release, and the commit that `after` was measured with. */
  previous: string;
  commit: string;
  rows: Row[];
}

/** The middle value, or the mean of the two in the middle. */
export function middleOf(values: number[]): number {
  const sorted = values.toSorted((a, b) => a - b);
  return (sorted[(sorted.length - 1) >> 1]! + sorted[sorted.length >> 1]!) / 2;
}

/** The change in percent: each run against the one of the last release beside it, and the middle of those. */
export const changeOf = ({ before, after }: Pick<Row, "before" | "after">): number =>
  middleOf(before.map((old, run) => (after[run]! / old - 1) * 100));

/** What keeps `version` from being released, one line for each row. */
export function problemsOf(metrics: ReleaseMetrics, previous: string, version: string): string[] {
  const problems: string[] = [];
  if (metrics.previous !== previous) {
    problems.push(`compares with ${metrics.previous}, not ${previous}`);
  }
  for (const kind of KINDS) {
    if (!metrics.rows.some((row) => row.kind === kind)) {
      problems.push(`has no row of ${kind}`);
    }
  }
  for (const row of metrics.rows) {
    const values = [...row.before, ...row.after];
    const isNew = row.before.length === 0 && row.after.length > 0;
    if (!values.every((v) => v > 0) || (row.before.length !== row.after.length && !isNew)) {
      problems.push(`${row.name}: needs as many runs of each version, all above 0`);
      continue;
    }
    const change = isNew ? 0 : changeOf(row) * (row.better === "higher" ? -1 : 1);
    const isApproved =
      row.accepted?.startsWith("approved-by-owner (") && row.accepted.includes(version);
    if (change > LIMITS[row.kind] && !isApproved) {
      problems.push(
        `${row.name} (${row.kind}) is ${change.toFixed(1)}% worse than ${previous} without an approval for ${version} in accepted`,
      );
    }
  }
  return problems;
}

/** The rows of a file with those of new runs. Runs are added, and sizes, which do not vary, replaced. Approvals stay. */
export function withRuns(saved: Row[], runs: Row[]): Row[] {
  const rows = runs.map((row) => {
    const old = saved.find(({ kind, name }) => kind === row.kind && name === row.name);
    if (!old) {
      return row;
    }
    const merged =
      row.kind === "size"
        ? row
        : { ...row, before: [...old.before, ...row.before], after: [...old.after, ...row.after] };
    return old.accepted ? { ...merged, accepted: old.accepted } : merged;
  });
  const names = new Set(runs.map(({ kind, name }) => `${kind} ${name}`));
  rows.push(...saved.filter(({ kind, name }) => !names.has(`${kind} ${name}`)));
  return rows.toSorted((a, b) => KINDS.indexOf(a.kind) - KINDS.indexOf(b.kind));
}

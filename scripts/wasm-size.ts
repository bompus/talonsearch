#!/usr/bin/env bun
// Keeps the browser engines small: a page downloads one before its first search. Compares what
// scripts/build-wasm.sh has built with the sizes in bench/results/wasm-sizes.json.
//
//   bun scripts/wasm-size.ts                   fails when one is over 1% larger or smaller than recorded, so
//                                              the record stays close to what a release ships
//   bun scripts/wasm-size.ts --record "<why>"  records the sizes; any growth needs the reason, so small steps
//                                              cannot add up unseen
//   bun scripts/wasm-size.ts --since <tag>     lists what grew since a release and why, for its notes
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { brotliCompressSync, constants, gzipSync } from "node:zlib";

const root = path.resolve(import.meta.dirname, "..");
const DIST = path.join(root, "packages/talonsearch/dist");
const FILE = "bench/results/wasm-sizes.json";
const ENGINES = [
  "talonsearch-en.wasm",
  "talonsearch.wasm",
  "talonsearch-bundle-en.wasm",
  "talonsearch-bundle.wasm",
];

interface Size {
  brotli: number;
  gzip: number;
  raw: number;
}
export interface Sizes {
  engines: Record<string, Size>;
  /** Why engines grew, the newest last. */
  grew: { date: string; engines: string[]; why: string }[];
}

/** The engines that are more than `percent` larger or smaller than before, with a line for each engine. */
export function compare(
  before: Sizes["engines"],
  now: Sizes["engines"],
  percent: number,
): { grew: string[]; shrank: string[]; lines: string[] } {
  const grew: string[] = [];
  const shrank: string[] = [];
  const kib = (bytes: number): string => (bytes / 1024).toFixed(1);
  const lines = [
    "| Engine | Before (KiB, Brotli) | Now (KiB, Brotli) | Change |",
    "| --- | ---: | ---: | ---: |",
  ];
  for (const [name, { brotli }] of Object.entries(now)) {
    const old = before[name]?.brotli;
    if (old === undefined) {
      lines.push(`| ${name} | | ${kib(brotli)} | new |`);
      continue;
    }
    // In whole numbers, or exactly 1% would be over 1%.
    const more = (brotli - old) * 100;
    if (more > old * percent) {
      grew.push(name);
    } else if (more < -old * percent) {
      shrank.push(name);
    }
    const shown = `${more > 0 ? "+" : ""}${(more / old).toFixed(2)}%`;
    lines.push(`| ${name} | ${kib(old)} | ${kib(brotli)} | ${shown} |`);
  }
  return { grew, shrank, lines };
}

/** The reasons that came since. The same one can come again on the same day. */
export function newReasons(then: Sizes["grew"], now: Sizes["grew"]): Sizes["grew"] {
  const known = then.map((reason) => JSON.stringify(reason));
  return now.filter((reason) => {
    const at = known.indexOf(JSON.stringify(reason));
    if (at >= 0) {
      known.splice(at, 1);
    }
    return at < 0;
  });
}

function measure(): Sizes["engines"] {
  const sizes: Sizes["engines"] = {};
  for (const name of ENGINES) {
    const file = path.join(DIST, name);
    if (!fs.existsSync(file)) {
      throw new Error(`${name} is not built; run \`bun run build:wasm\``);
    }
    const bytes = fs.readFileSync(file);
    const params = {
      [constants.BROTLI_PARAM_QUALITY]: 11,
      [constants.BROTLI_PARAM_SIZE_HINT]: bytes.length,
    };
    sizes[name] = {
      brotli: brotliCompressSync(bytes, { params }).length,
      gzip: gzipSync(bytes, { level: 9 }).length,
      raw: bytes.length,
    };
  }
  return sizes;
}

function show(lines: string[]): void {
  console.log(lines.join("\n"));
  const summary = process.env["GITHUB_STEP_SUMMARY"];
  if (summary) {
    fs.appendFileSync(summary, `${lines.join("\n")}\n`);
  }
}

function main(option: string | undefined, value: string): string | undefined {
  const recorded = JSON.parse(fs.readFileSync(path.join(root, FILE), "utf8")) as Sizes;
  if (option === "--since") {
    if (value === "") {
      return "--since needs the tag of a release";
    }
    const git = spawnSync("git", ["show", `${value}:${FILE}`], { cwd: root, encoding: "utf8" });
    if (git.status !== 0) {
      // A misspelled tag must not look like a release without sizes.
      const tag = spawnSync("git", ["rev-parse", "--verify", "--quiet", `${value}^{commit}`], {
        cwd: root,
      });
      if (tag.status !== 0) {
        return `there is no release ${value} here`;
      }
      console.log(`${value} has no ${FILE}, so there is nothing to compare with`);
      return undefined;
    }
    const then = JSON.parse(git.stdout) as Sizes;
    const { grew, lines } = compare(then.engines, recorded.engines, 0);
    const reasons = newReasons(then.grew, recorded.grew);
    // A revert can bring back a larger size without one.
    const unsaid = grew.filter((name) => !reasons.some(({ engines }) => engines.includes(name)));
    show([
      ...lines,
      "",
      ...reasons.map(({ engines, why }) => `- ${engines.join(", ")}: ${why}`),
      ...unsaid.map((name) => `- ${name}: grew, and no reason is recorded since ${value}`),
    ]);
    return undefined;
  }
  const now = measure();
  const { grew, shrank, lines } = compare(recorded.engines, now, 1);
  show(lines);
  if (option === undefined) {
    if (grew.length > 0) {
      return `${grew.join(", ")} grew by over 1%. Make the change smaller, or record why it is worth the download: bun scripts/wasm-size.ts --record "<why>"`;
    }
    return shrank.length > 0
      ? `${shrank.join(", ")} shrank by over 1%. Record it, or later growth would go unseen: bun scripts/wasm-size.ts --record "<why>"`
      : undefined;
  }
  if (option !== "--record") {
    return `unknown option ${option}; the options are --record and --since`;
  }
  const engines = compare(recorded.engines, now, 0).grew;
  const why = value.trim();
  if (engines.length > 0 && why.length < 10) {
    return `${engines.join(", ")} grew, so say why: --record "<why>"`;
  }
  const date = new Date().toISOString().slice(0, 10);
  const reasons = engines.length > 0 ? [{ date, engines, why }] : [];
  const next: Sizes = { engines: now, grew: [...recorded.grew, ...reasons] };
  fs.writeFileSync(path.join(root, FILE), `${JSON.stringify(next, null, 2)}\n`);
  return undefined;
}

if (import.meta.main) {
  const problem = main(process.argv[2], process.argv[3] ?? "");
  if (problem !== undefined) {
    console.error(problem);
    process.exit(1);
  }
}

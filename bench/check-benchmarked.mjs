// Release & docs gate:
// 1. Verifies README.md and docs/benchmarks.md match bench/results/*.json. (Generated charts and tables
//    are checked by `bun bench/render-charts.ts --check`.)
// 2. Unless `--docs` is passed, verifies that the git tree hashes of crates/, native/ and packages/ match bench/results/benchmarked.json.
// Usage: bun bench/check-benchmarked.mjs [--docs | --record]
import { execFileSync } from "node:child_process";
import { readdirSync, readFileSync, writeFileSync } from "node:fs";

const root = new URL("..", import.meta.url);
const benchFile = new URL("./results/benchmarked.json", import.meta.url);
const latestFile = new URL("./results/latest.json", import.meta.url);
const pkg = JSON.parse(
  readFileSync(new URL("../packages/talonsearch/package.json", import.meta.url), "utf8"),
);
const version = String(pkg.version);

/** @param {string} dir */
function gitTree(dir) {
  return execFileSync("git", ["rev-parse", `HEAD:${dir}`], { encoding: "utf8", cwd: root }).trim();
}

const latest = JSON.parse(readFileSync(latestFile, "utf8"));
const compare = JSON.parse(
  readFileSync(new URL("./results/compare-10m.json", import.meta.url), "utf8"),
);
function checkDocsAndCharts() {
  const readme = readFileSync(new URL("../README.md", import.meta.url), "utf8");
  const benchDoc = readFileSync(new URL("../docs/benchmarks.md", import.meta.url), "utf8");

  const expectedDisk = `${Number(latest.diskMB).toFixed(2)} MiB`;
  const expectedBuild = `${Number(latest.buildSec).toFixed(2)} s`;
  /** @param {number} docs */
  const serverAt = (docs) =>
    compare.sizes
      .find((/** @type {{ docs: number }} */ s) => s.docs === docs)
      .engines.find((/** @type {{ id: string }} */ e) => e.id === "talonsearch_daemon");
  const headline = serverAt(1_000_000);
  const atScale = serverAt(10_000_000);

  const requiredReadme = [
    `${headline.indexDiskMB.toFixed(0)} MiB index`,
    `${headline.memoryMB.toFixed(0)} MiB of memory`,
    `${headline.buildSec.toFixed(2)} second build`,
    `**${atScale.buildSec.toFixed(1)} s**`,
    `**${(atScale.indexDiskMB / 1024).toFixed(2)} GiB**`,
    `**${atScale.memoryMB.toFixed(0)} MiB**`,
  ];
  const charts = readdirSync(new URL("../docs/", import.meta.url)).filter((f) =>
    f.endsWith(".svg"),
  );
  for (const file of [
    "README.md",
    "llms.txt",
    "docs/benchmarks.md",
    "docs/guide.md",
    ...charts.map((f) => `docs/${f}`),
  ]) {
    if (/\d\s*µs|microsecond/i.test(readFileSync(new URL(`../${file}`, import.meta.url), "utf8"))) {
      console.error(`${file} shows microseconds; write ms, with three decimals under 0.1`);
      process.exit(1);
    }
  }
  const missingReadme = requiredReadme.filter((s) => !readme.includes(s));
  if (missingReadme.length > 0) {
    console.error(
      `README.md headline/scaling figures drifted; missing: ${missingReadme.join(", ")}`,
    );
    process.exit(1);
  }

  const requiredBenchDoc = [expectedDisk, expectedBuild];
  const missingBenchDoc = requiredBenchDoc.filter((s) => !benchDoc.includes(s));
  if (missingBenchDoc.length > 0) {
    console.error(`docs/benchmarks.md figures drifted; missing: ${missingBenchDoc.join(", ")}`);
    process.exit(1);
  }
}

checkDocsAndCharts();

if (process.argv.includes("--docs")) {
  console.log(`benchmark docs and SVG charts verified for v${version}`);
  process.exit(0);
}

const cratesTree = gitTree("crates");
const nativeTree = gitTree("native");
const packagesTree = gitTree("packages");

if (process.argv.includes("--record")) {
  writeFileSync(
    benchFile,
    `${JSON.stringify(
      {
        version,
        cratesTree,
        nativeTree,
        packagesTree,
        date: new Date().toISOString().slice(0, 10),
      },
      null,
      2,
    )}\n`,
  );
  console.log(
    `recorded benchmark gate for v${version} (${cratesTree.slice(0, 8)} / ${nativeTree.slice(0, 8)} / ${packagesTree.slice(0, 8)})`,
  );
} else {
  const recorded = JSON.parse(readFileSync(benchFile, "utf8"));
  if (
    recorded.version !== version ||
    recorded.cratesTree !== cratesTree ||
    recorded.nativeTree !== nativeTree ||
    recorded.packagesTree !== packagesTree
  ) {
    console.error(
      `benchmarks recorded for v${recorded.version} (${recorded.cratesTree}/${recorded.nativeTree}/${recorded.packagesTree}); current is v${version} (${cratesTree}/${nativeTree}/${packagesTree}). Re-run benchmarks and --record.`,
    );
    process.exit(1);
  }
  console.log(`benchmarks and README figures verified for v${version} (${recorded.date})`);
}

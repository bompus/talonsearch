// Release & docs gate:
// 1. Verifies README.md, docs/benchmarks.md, and docs/scaling-*.svg match bench/results/*.json.
// 2. Unless `--docs` is passed, verifies crates/ and packages/ git tree hashes match bench/results/benchmarked.json.
// Usage: bun bench/check-benchmarked.mjs [--docs | --record]
import { execFileSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";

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
const shootout = JSON.parse(
  readFileSync(new URL("./results/shootout-200k.json", import.meta.url), "utf8"),
);
const scaling = JSON.parse(
  readFileSync(new URL("./results/scaling-10m.json", import.meta.url), "utf8"),
);

function checkDocsAndCharts() {
  const readme = readFileSync(new URL("../README.md", import.meta.url), "utf8");
  const benchDoc = readFileSync(new URL("../docs/benchmarks.md", import.meta.url), "utf8");
  const scalingDark = readFileSync(new URL("../docs/scaling-dark.svg", import.meta.url), "utf8");
  const scalingLight = readFileSync(new URL("../docs/scaling-light.svg", import.meta.url), "utf8");

  const expectedDisk = `${Number(latest.diskMB).toFixed(2)} MB`;
  const expectedBuild = `${Number(latest.buildSec).toFixed(2)} s`;
  const talon = shootout.engines.find(
    (/** @type {{ id: string }} */ e) => e.id === "talonsearch_embedded",
  );
  const expectedShootoutDisk = `${Number(talon.indexDiskMB).toFixed(2)} MB`;
  const expectedShootoutBuild = `${Number(talon.buildSec).toFixed(2)} s`;
  const tenM = scaling.tiers.find((/** @type {{ docs: number }} */ p) => p.docs === 10_000_000);
  const expected10mBuild = `${Number(tenM.buildSec).toFixed(1)} s`;
  const expected10mDocsPerSec = `${Number(tenM.docsPerSec).toLocaleString("en-US")} docs/sec`;
  const expected10mRss = `${Number(tenM.daemonRssMB).toFixed(1)} MB`;
  const expected10mDiskMiB = `${Number(tenM.diskMB).toLocaleString("en-US", {
    minimumFractionDigits: 1,
    maximumFractionDigits: 1,
  })} MiB`;
  const expected10mDiskGb = `${(Number(tenM.diskMB) / 1024).toFixed(2)} GB`;
  const expected10mSubtitle = `10M docs in ${expected10mBuild}, ${expected10mDiskGb} disk, ${Number(tenM.daemonRssMB).toFixed(0)} MB daemon RAM`;

  const requiredReadme = [
    expectedDisk,
    expectedBuild,
    expectedShootoutDisk,
    expectedShootoutBuild,
    expected10mBuild,
    expected10mDocsPerSec,
    expected10mRss,
    expected10mDiskMiB,
  ];
  const missingReadme = requiredReadme.filter((s) => !readme.includes(s));
  if (missingReadme.length > 0) {
    console.error(
      `README.md headline/scaling figures drifted; missing: ${missingReadme.join(", ")}`,
    );
    process.exit(1);
  }

  const requiredBenchDoc = [expectedDisk, expectedBuild, expected10mDiskMiB, expected10mRss];
  const missingBenchDoc = requiredBenchDoc.filter((s) => !benchDoc.includes(s));
  if (missingBenchDoc.length > 0) {
    console.error(`docs/benchmarks.md figures drifted; missing: ${missingBenchDoc.join(", ")}`);
    process.exit(1);
  }

  for (const [name, svg] of [
    ["docs/scaling-dark.svg", scalingDark],
    ["docs/scaling-light.svg", scalingLight],
  ]) {
    if (!svg?.includes(expected10mSubtitle)) {
      console.error(`${name} subtitle drifted; expected "${expected10mSubtitle}"`);
      process.exit(1);
    }
  }
}

checkDocsAndCharts();

if (process.argv.includes("--docs")) {
  console.log(`benchmark docs and SVG charts verified for v${version}`);
  process.exit(0);
}

const cratesTree = gitTree("crates");
const packagesTree = gitTree("packages");

if (process.argv.includes("--record")) {
  writeFileSync(
    benchFile,
    `${JSON.stringify(
      { version, cratesTree, packagesTree, date: new Date().toISOString().slice(0, 10) },
      null,
      2,
    )}\n`,
  );
  console.log(
    `recorded benchmark gate for v${version} (${cratesTree.slice(0, 8)} / ${packagesTree.slice(0, 8)})`,
  );
} else {
  const recorded = JSON.parse(readFileSync(benchFile, "utf8"));
  if (
    recorded.version !== version ||
    recorded.cratesTree !== cratesTree ||
    recorded.packagesTree !== packagesTree
  ) {
    console.error(
      `benchmarks recorded for v${recorded.version} (${recorded.cratesTree}/${recorded.packagesTree}); current is v${version} (${cratesTree}/${packagesTree}). Re-run benchmarks and --record.`,
    );
    process.exit(1);
  }
  console.log(`benchmarks and README figures verified for v${version} (${recorded.date})`);
}

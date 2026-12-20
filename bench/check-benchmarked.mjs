// Release gate:
// 1. Verifies crates/ and packages/ git tree hashes match bench/results/benchmarked.json.
// 2. Verifies README.md headline benchmark numbers match bench/results/latest.json (zero stale claims).
// Usage: node bench/check-benchmarked.mjs [--record]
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

const cratesTree = gitTree("crates");
const packagesTree = gitTree("packages");
const latest = JSON.parse(readFileSync(latestFile, "utf8"));

// Verify README.md contains the exact headline diskMB & buildSec from latest.json
function checkReadmeNumbers() {
  const readme = readFileSync(new URL("../README.md", import.meta.url), "utf8");
  const expectedDisk = `${Number(latest.diskMB).toFixed(2)} MB`;
  const expectedBuild = `${Number(latest.buildSec).toFixed(2)} s`;
  if (!readme.includes(expectedDisk) || !readme.includes(expectedBuild)) {
    console.error(
      `README.md headline figures drifted from bench/results/latest.json (expected "${expectedDisk}" and "${expectedBuild}")`,
    );
    process.exit(1);
  }
}

if (process.argv.includes("--record")) {
  checkReadmeNumbers();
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
  checkReadmeNumbers();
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

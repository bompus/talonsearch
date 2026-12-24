// Verifies that target/release native binaries (libtalonsearch_ffi + talonsearchd + talonsearch-pg-cdc)
// match the current `crates/` git tree + dirty diff stamp, rebuilding automatically if stale.
// Usage:
//   bun scripts/ensure-native.mjs           # accept matching release or quick build; else build release
//   bun scripts/ensure-native.mjs --quick   # build with [profile.quick] (fast edit-test loop; never benchmark)
//   bun scripts/ensure-native.mjs --release # require a matching [profile.release] build
// It uses Bun's zstd where that can be built. TALONSEARCH_BUN_ZSTD in the environment decides instead: empty for
// the C zstd, or a folder that native/bun-zstd/build.ts printed.
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  copyFileSync,
  existsSync,
  lstatSync,
  mkdirSync,
  readFileSync,
  readlinkSync,
  writeFileSync,
} from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { buildLibrary, builtLibrary } from "../native/bun-zstd/build.ts";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const wantQuick = process.argv.includes("--quick");
const requireRelease = process.argv.includes("--release");

const libName =
  process.platform === "darwin"
    ? "libtalonsearch_ffi.dylib"
    : process.platform === "win32"
      ? "talonsearch_ffi.dll"
      : "libtalonsearch_ffi.so";
const sqliteLibName =
  process.platform === "darwin"
    ? "libtalonsearch_sqlite.dylib"
    : process.platform === "win32"
      ? "talonsearch_sqlite.dll"
      : "libtalonsearch_sqlite.so";
const daemonName = process.platform === "win32" ? "talonsearchd.exe" : "talonsearchd";
const cdcName = process.platform === "win32" ? "talonsearch-pg-cdc.exe" : "talonsearch-pg-cdc";
const mysqlCdcName =
  process.platform === "win32" ? "talonsearch-mysql-cdc.exe" : "talonsearch-mysql-cdc";

const cliName = process.platform === "win32" ? "talonsearch.exe" : "talonsearch";

const releaseDir = path.join(root, "target", "release");
const libPath = path.join(releaseDir, libName);
const sqliteLibPath = path.join(releaseDir, sqliteLibName);
const daemonPath = path.join(releaseDir, daemonName);
const cdcPath = path.join(releaseDir, cdcName);
const mysqlCdcPath = path.join(releaseDir, mysqlCdcName);
const cliPath = path.join(releaseDir, cliName);
const stampFile = path.join(releaseDir, ".talonsearch-native.stamp");

const sources = ["crates", "native", "Cargo.toml", "Cargo.lock"];

/** @param {string[]} args */
function git(args, rejectStderr = false) {
  const r = spawnSync("git", args, {
    cwd: root,
    encoding: "buffer",
    maxBuffer: 256 * 1024 * 1024,
  });
  return r.status === 0 && (!rejectStderr || r.stderr.length === 0) ? r.stdout : null;
}

function cratesSourceStamp() {
  const head = git(["rev-parse", "--short=12", "HEAD"]);
  const tree = git(["rev-parse", "HEAD:crates"]);
  if (!head || !tree) {
    return null;
  }
  const base = `${head.toString().trim()}:${tree.toString().trim()}`;
  const untracked = git(
    ["ls-files", "--others", "--exclude-standard", "-z", "--", ...sources],
    true,
  );
  const status = git(["status", "--porcelain", "--", ...sources]);
  if (untracked === null || status === null) {
    throw new Error("cannot inspect git status for crates/");
  }
  if (status.length === 0 && untracked.length === 0) {
    return base;
  }
  const diff = git(["diff", "HEAD", "--binary", "--", ...sources]);
  if (diff === null) {
    throw new Error("cannot read git diff for crates/");
  }
  const hash = createHash("sha256").update(status).update(diff);
  const paths = [];
  for (let start = 0; start < untracked.length;) {
    const end = untracked.indexOf(0, start);
    if (end === -1) {
      break;
    }
    paths.push(untracked.subarray(start, end));
    start = end + 1;
  }
  paths.sort((a, b) => Buffer.compare(a, b));
  for (const relBuf of paths) {
    const rel = relBuf.toString("utf8");
    const abs = path.join(root, rel);
    const st = lstatSync(abs);
    const isLink = st.isSymbolicLink();
    if (!isLink && !st.isFile()) {
      continue;
    }
    const content = isLink ? readlinkSync(abs, { encoding: "buffer" }) : readFileSync(abs);
    hash
      .update("\0")
      .update(relBuf)
      .update("\0")
      .update(isLink ? "l" : "f");
    hash.update(createHash("sha256").update(content).digest());
  }
  return `${base}+${hash.digest("hex").slice(0, 16)}`;
}

function findCargo() {
  if (process.env["CARGO_BIN"] && existsSync(process.env["CARGO_BIN"])) {
    return process.env["CARGO_BIN"];
  }
  const probe = spawnSync("cargo", ["--version"], { encoding: "utf8" });
  if (probe.status === 0) {
    return "cargo";
  }
  const homeCargo = path.join(
    os.homedir(),
    ".cargo",
    "bin",
    process.platform === "win32" ? "cargo.exe" : "cargo",
  );
  if (existsSync(homeCargo)) {
    return homeCargo;
  }
  return null;
}

const wantStamp = cratesSourceStamp();
const chosenZstd = process.env["TALONSEARCH_BUN_ZSTD"];
/** @param {string | undefined} dir */
const zstdStamp = (dir) => (dir ? path.basename(dir) : "c");
const haveBins =
  existsSync(libPath) &&
  existsSync(sqliteLibPath) &&
  existsSync(daemonPath) &&
  existsSync(cdcPath) &&
  existsSync(mysqlCdcPath) &&
  existsSync(cliPath);

if (haveBins && wantStamp !== null) {
  let haveStamp = "";
  let haveProfile = "";
  let haveZstd = "";
  if (existsSync(stampFile)) {
    const parts = readFileSync(stampFile, "utf8").trim().split(/\s+/);
    haveStamp = parts[0] ?? "";
    haveProfile = parts[1] ?? "";
    haveZstd = parts[2] ?? "";
  }
  // Binaries with the C zstd stay in use until Bun's library is there.
  if (haveStamp === wantStamp && haveZstd === zstdStamp(chosenZstd ?? builtLibrary())) {
    if (wantQuick && haveProfile === "quick") {
      process.exit(0);
    }
    if (!wantQuick && (!requireRelease || haveProfile === "release")) {
      if (haveProfile === "quick") {
        console.log(
          "[ensure-native] using quick (unoptimized) native build; run `bun run build:native` before benchmarking",
        );
      }
      process.exit(0);
    }
  }
}

if (haveBins && wantStamp === null && !wantQuick && !requireRelease) {
  process.exit(0);
}

const cargo = findCargo();
if (!cargo) {
  if (haveBins) {
    console.error("[ensure-native] warning: cargo not found; using existing native binaries as-is");
    process.exit(0);
  }
  console.error(
    "[ensure-native] native binaries missing and cargo not found on PATH; install Rust and run `bun run build:native`",
  );
  process.exit(1);
}

const profile = wantQuick ? "quick" : "release";
const pkgArgs = [
  "-p",
  "talonsearch-ffi",
  "-p",
  "talonsearch-sqlite",
  "-p",
  "talonsearchd",
  "-p",
  "talonsearch-pg-cdc",
  "-p",
  "talonsearch-mysql-cdc",
  "-p",
  "talonsearch-cli",
];
const cargoArgs = wantQuick
  ? ["build", "--profile", "quick", "--locked", ...pkgArgs]
  : ["build", "--release", "--locked", ...pkgArgs];

console.log(
  `[ensure-native] building talonsearch-ffi + talonsearch-sqlite + talonsearchd + talonsearch-pg-cdc + talonsearch-mysql-cdc + talonsearch (${profile})...`,
);
const zstd = chosenZstd ?? (await buildLibrary(true)) ?? "";
const env = { ...process.env, TALONSEARCH_BUN_ZSTD: zstd };
const build = spawnSync(cargo, cargoArgs, { cwd: root, env, stdio: "inherit" });
if (build.status !== 0) {
  process.exit(build.status ?? 1);
}

if (wantQuick) {
  const quickDir = path.join(root, "target", "quick");
  mkdirSync(releaseDir, { recursive: true });
  copyFileSync(path.join(quickDir, libName), libPath);
  copyFileSync(path.join(quickDir, sqliteLibName), sqliteLibPath);
  copyFileSync(path.join(quickDir, daemonName), daemonPath);
  copyFileSync(path.join(quickDir, cdcName), cdcPath);
  copyFileSync(path.join(quickDir, mysqlCdcName), mysqlCdcPath);
  copyFileSync(path.join(quickDir, cliName), cliPath);
}

if (wantStamp !== null) {
  writeFileSync(stampFile, `${wantStamp} ${profile} ${zstdStamp(zstd)}\n`);
}

import { afterAll, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { withoutGitVariables } from "../../../scripts/git-env.ts";
import { nativeLibFilename } from "../src/native-core.ts";

const ROOT = path.resolve(import.meta.dir, "../../..");
const dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_ensure_"));
afterAll(() => fs.rmSync(dir, { recursive: true, force: true }));

// Like Cargo, it builds a profile once, and links the result to the place where people look for it.
const CARGO = `#!${process.execPath}
import fs from "node:fs";
const profile = process.argv.includes("quick") ? "quick" : "release";
const names = [${JSON.stringify(nativeLibFilename())}, "talonsearch", "talonsearchd",
  ${JSON.stringify(nativeLibFilename().replace("_ffi", "_sqlite"))}];
fs.mkdirSync("target/" + profile + "/deps", { recursive: true });
for (const name of names) {
  const built = "target/" + profile + "/deps/" + name;
  if (!fs.existsSync(built)) fs.writeFileSync(built, profile);
  fs.rmSync("target/" + profile + "/" + name, { force: true });
  fs.linkSync(built, "target/" + profile + "/" + name);
}
`;

test.skipIf(process.platform === "win32")("a release build after a quick one is a release", () => {
  for (const file of ["scripts/ensure-native.mjs", "native/bun-zstd/build.ts"]) {
    fs.cpSync(path.join(ROOT, file), path.join(dir, file));
  }
  fs.mkdirSync(path.join(dir, "crates"));
  fs.writeFileSync(path.join(dir, "crates/lib.rs"), "");
  fs.writeFileSync(path.join(dir, ".gitignore"), "target\ncargo.mjs\n");
  const cargo = path.join(dir, "cargo.mjs");
  fs.writeFileSync(cargo, CARGO, { mode: 0o755 });
  const run = (cmd: string, args: string[]) => {
    // From a Git hook, these would name the repository of the hook.
    const own = withoutGitVariables(process.env);
    const env = {
      ...own,
      CARGO_BIN: cargo,
      TALONSEARCH_BUN_ZSTD: "",
      TALONSEARCH_NATIVE_PROFILE: "",
    };
    const r = spawnSync(cmd, args, { cwd: dir, env, encoding: "utf8" });
    expect(r.status, `${cmd} ${args.join(" ")}\n${r.stdout}${r.stderr}`).toBe(0);
  };
  run("git", ["init", "-q"]);
  run("git", ["add", "."]);
  const author = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
  run("git", [...author, "commit", "-qm", "first"]);
  for (const profile of ["release", "quick", "release"]) {
    run(process.execPath, ["scripts/ensure-native.mjs", `--${profile}`]);
    const built = fs.readFileSync(path.join(dir, "target/release", nativeLibFilename()), "utf8");
    expect(built).toBe(profile);
  }

  // `--ffi` rebuilds only libtalonsearch_ffi and does not leave a stale full-build stamp.
  run(process.execPath, ["scripts/ensure-native.mjs", "--quick", "--ffi"]);
  expect(fs.readFileSync(path.join(dir, "target/release", nativeLibFilename()), "utf8")).toBe(
    "quick",
  );
  expect(fs.existsSync(path.join(dir, "target/release/.talonsearch-native.stamp"))).toBe(false);
  run(process.execPath, ["scripts/ensure-native.mjs", "--release"]);
  expect(fs.readFileSync(path.join(dir, "target/release", nativeLibFilename()), "utf8")).toBe(
    "release",
  );
});

test.skipIf(process.platform === "win32")(
  "--prefer-quick builds quick when absent, preserves release, and honors TALONSEARCH_NATIVE_PROFILE=release",
  () => {
    const repo = fs.mkdtempSync(path.join(dir, "prefer_quick_"));
    for (const file of ["scripts/ensure-native.mjs", "native/bun-zstd/build.ts"]) {
      fs.cpSync(path.join(ROOT, file), path.join(repo, file));
    }
    fs.mkdirSync(path.join(repo, "crates"));
    fs.writeFileSync(path.join(repo, "crates/lib.rs"), "");
    fs.writeFileSync(path.join(repo, ".gitignore"), "target\ncargo.mjs\ncargo-calls.log\n");
    const callsLog = path.join(repo, "cargo-calls.log");
    const cargo = path.join(repo, "cargo.mjs");
    fs.writeFileSync(
      cargo,
      `${CARGO}fs.appendFileSync(${JSON.stringify(callsLog)}, profile + "\\n");\n`,
      { mode: 0o755 },
    );
    const run = (cmd: string, args: string[], extraEnv: Record<string, string> = {}) => {
      const own = withoutGitVariables(process.env);
      const env = {
        ...own,
        CARGO_BIN: cargo,
        TALONSEARCH_BUN_ZSTD: "",
        TALONSEARCH_NATIVE_PROFILE: "",
        ...extraEnv,
      };
      return spawnSync(cmd, args, { cwd: repo, env, encoding: "utf8" });
    };
    const mustPass = (cmd: string, args: string[], extraEnv: Record<string, string> = {}) => {
      const r = run(cmd, args, extraEnv);
      expect(r.status, `${cmd} ${args.join(" ")}\n${r.stdout}${r.stderr}`).toBe(0);
    };
    const readLib = () =>
      fs.readFileSync(path.join(repo, "target/release", nativeLibFilename()), "utf8");
    const cargoCalls = () =>
      fs.existsSync(callsLog) ? fs.readFileSync(callsLog, "utf8").trim().split("\n") : [];

    mustPass("git", ["init", "-q"]);
    mustPass("git", ["add", "."]);
    const author = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    mustPass("git", [...author, "commit", "-qm", "first"]);

    // Fresh checkout with no binaries builds quick under --prefer-quick.
    mustPass(process.execPath, ["scripts/ensure-native.mjs", "--prefer-quick"]);
    expect(readLib()).toBe("quick");
    expect(cargoCalls()).toEqual(["quick"]);

    // Second --prefer-quick reuses quick without invoking cargo.
    mustPass(process.execPath, ["scripts/ensure-native.mjs", "--prefer-quick"]);
    expect(readLib()).toBe("quick");
    expect(cargoCalls()).toEqual(["quick"]);

    // TALONSEARCH_NATIVE_PROFILE=release upgrades quick to release under --prefer-quick.
    mustPass(process.execPath, ["scripts/ensure-native.mjs", "--prefer-quick"], {
      TALONSEARCH_NATIVE_PROFILE: "release",
    });
    expect(readLib()).toBe("release");
    expect(cargoCalls()).toEqual(["quick", "release"]);

    // --prefer-quick after --release preserves release without overwriting binaries or invoking cargo.
    mustPass(process.execPath, ["scripts/ensure-native.mjs", "--prefer-quick"]);
    expect(readLib()).toBe("release");
    expect(cargoCalls()).toEqual(["quick", "release"]);

    // TALONSEARCH_NATIVE_PROFILE=release with matching release also avoids rebuilding.
    mustPass(process.execPath, ["scripts/ensure-native.mjs", "--prefer-quick"], {
      TALONSEARCH_NATIVE_PROFILE: "release",
    });
    expect(readLib()).toBe("release");
    expect(cargoCalls()).toEqual(["quick", "release"]);

    // Reject unknown TALONSEARCH_NATIVE_PROFILE and conflicting --quick + TALONSEARCH_NATIVE_PROFILE=release.
    const unknown = run(process.execPath, ["scripts/ensure-native.mjs", "--prefer-quick"], {
      TALONSEARCH_NATIVE_PROFILE: "bogus",
    });
    expect(unknown.status).toBe(2);
    expect(unknown.stderr).toContain("unknown TALONSEARCH_NATIVE_PROFILE");

    const conflict = run(process.execPath, ["scripts/ensure-native.mjs", "--quick"], {
      TALONSEARCH_NATIVE_PROFILE: "release",
    });
    expect(conflict.status).toBe(2);
    expect(conflict.stderr).toContain("conflicting options");
  },
);

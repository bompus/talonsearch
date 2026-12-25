// Puts Bun's memory allocator (oven-sh/bun, src/malloc, MIT) into crates/bun-malloc and applies our patch.
//
//   bun scripts/update-bun-malloc.ts            the newest commit on Bun's main branch
//   bun scripts/update-bun-malloc.ts <commit>   that commit
//   bun scripts/update-bun-malloc.ts --check    fail unless the files are what the above makes of UPSTREAM's commit
//
// Ours are Cargo.toml, Cargo.lock, LICENSE, README.md, UPSTREAM and stable.patch. Every other file is replaced.
// When the patch no longer applies: change the files by hand, then `git diff --no-index` them against Bun's.
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const crate = path.resolve(import.meta.dir, "../crates/bun-malloc");
const ours = new Set([
  "Cargo.toml",
  "Cargo.lock",
  "LICENSE",
  "README.md",
  "UPSTREAM",
  "stable.patch",
  "target",
]);
const theirs = (name: string): boolean => !ours.has(name);

function run(cwd: string, command: string, ...args: string[]): string {
  const p = spawnSync(command, args, { cwd, encoding: "utf8" });
  if (p.status !== 0) {
    throw new Error(`${command} ${args.join(" ")} failed: ${p.stderr || String(p.error)}`);
  }
  return p.stdout.trim();
}

function filesIn(dir: string): Map<string, string> {
  const files = new Map<string, string>();
  for (const e of fs.readdirSync(dir, { recursive: true, withFileTypes: true })) {
    const name = path.relative(dir, path.join(e.parentPath, e.name));
    if (e.isFile() && theirs(name.split(path.sep)[0]!)) {
      files.set(name, fs.readFileSync(path.join(dir, name), "utf8"));
    }
  }
  return files;
}

const check = process.argv[2] === "--check";
const current = fs.readFileSync(path.join(crate, "UPSTREAM"), "utf8").trim();
const wanted = check ? current : (process.argv[2] ?? "main");
const cache = path.join(os.homedir(), ".cache");
fs.mkdirSync(cache, { recursive: true });
const tmp = fs.mkdtempSync(path.join(cache, "bun-malloc-"));
try {
  run(tmp, "git", "init", "-q");
  run(tmp, "git", "remote", "add", "origin", "https://github.com/oven-sh/bun.git");
  run(tmp, "git", "sparse-checkout", "set", "src/malloc");
  run(tmp, "git", "fetch", "-q", "--depth", "1", "--filter=blob:none", "origin", wanted);
  run(tmp, "git", "checkout", "-q", "FETCH_HEAD");
  const commit = run(tmp, "git", "rev-parse", "HEAD");
  run(tmp, "git", "apply", path.join(crate, "stable.patch"));
  // Without mimalloc's C names. Our library would export them, and mix with a mimalloc in the program that loads it.
  // Bun's tests link to the one that stays.
  const capi = path.join(tmp, "src/malloc/capi.rs");
  const text = fs.readFileSync(capi, "utf8");
  const unnamed = text.replaceAll(
    /^#\[unsafe\(no_mangle\)\]\n(?!.*\bmi_let_exclusive_arenas_fail\b)/gm,
    "",
  );
  if (unnamed.split("#[unsafe(no_mangle)]").length !== 2) {
    throw new Error("capi.rs exports its names in another way than before; look at it");
  }
  fs.writeFileSync(capi, unnamed);
  const next = filesIn(path.join(tmp, "src/malloc"));
  const now = filesIn(crate);
  const changed = [...new Set([...next.keys(), ...now.keys()])].filter(
    (f) => next.get(f) !== now.get(f),
  );
  if (check) {
    if (changed.length > 0) {
      console.error(`crates/bun-malloc is not ${commit} plus stable.patch: ${changed.join(", ")}`);
      process.exitCode = 1;
    } else {
      console.log(`crates/bun-malloc is ${commit} plus stable.patch`);
    }
  } else {
    // A whole new directory, swapped in once it is complete.
    const fresh = `${crate}.new`;
    const old = `${crate}.old`;
    fs.rmSync(fresh, { recursive: true, force: true });
    fs.mkdirSync(fresh);
    for (const f of ours) {
      if (f !== "target" && fs.existsSync(path.join(crate, f))) {
        fs.copyFileSync(path.join(crate, f), path.join(fresh, f));
      }
    }
    for (const [f, text] of next) {
      fs.mkdirSync(path.dirname(path.join(fresh, f)), { recursive: true });
      fs.writeFileSync(path.join(fresh, f), text);
    }
    fs.writeFileSync(path.join(fresh, "UPSTREAM"), `${commit}\n`);
    fs.renameSync(crate, old);
    fs.renameSync(fresh, crate);
    fs.rmSync(old, { recursive: true, force: true });
    console.log(`${current.slice(0, 9)} -> ${commit.slice(0, 9)}, ${changed.length} files changed`);
    console.log(`https://github.com/oven-sh/bun/compare/${current}...${commit}`);
  }
} finally {
  fs.rmSync(tmp, { recursive: true, force: true });
}

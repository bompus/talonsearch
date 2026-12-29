// Builds Bun's zstd (oven-sh/bun, src/zstd) as a static library with a C interface.
//
//   bun native/bun-zstd/build.ts                 prints the folder of the library, built if it is not there yet
//   bun native/bun-zstd/build.ts --if-possible   where something it needs is missing: says what, and prints nothing
//   bun native/bun-zstd/build.ts --update [ref]  moves BUN_COMMIT and Cargo.lock to Bun's main branch, or to `ref`
//
// `TALONSEARCH_BUN_ZSTD=<that folder> cargo build` uses it. The source comes from the commit in BUN_COMMIT. That
// commit names the Rust nightly and the commit of Highway, and Cargo.lock names the crates. Without
// `--if-possible`, rustup installs that nightly if it is missing.
import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { promisify } from "node:util";

const here = import.meta.dir;
const target = "x86_64-unknown-linux-gnu";
const library = "libtalonsearch_bunzstd.a";
const crateFiles = ["Cargo.toml", "Cargo.lock", "build_options.rs", "src/lib.rs"];
const cache = path.join(
  process.env["XDG_CACHE_HOME"] || path.join(os.homedir(), ".cache"),
  "talonsearch/bun-zstd",
);
// Settings of the caller for Cargo, Rust or Git are not for this build.
const env: NodeJS.ProcessEnv = Object.fromEntries(
  Object.entries(process.env).filter(
    ([name]) => /^(CARGO|RUSTUP)_HOME$/.test(name) || !/^(CARGO|RUST|GIT_)/.test(name),
  ),
);
env["PATH"] = `${process.env["PATH"]}:${path.join(os.homedir(), ".cargo/bin")}`;

async function run(cwd: string, command: string, ...args: string[]): Promise<string> {
  const { stdout } = await promisify(execFile)(command, args, { cwd, env, maxBuffer: 1 << 28 });
  return stdout.trim();
}

const bunCommit = (): string => fs.readFileSync(path.join(here, "BUN_COMMIT"), "utf8").trim();

/** Where the library for these files is, or will be. */
function libraryFolder(): string {
  const hash = createHash("sha256");
  for (const file of ["BUN_COMMIT", "build.ts", ...crateFiles]) {
    hash.update(fs.readFileSync(path.join(here, file))).update("\0");
  }
  return path.join(
    cache,
    `${bunCommit().slice(0, 9)}-${target}-${hash.digest("hex").slice(0, 12)}`,
  );
}

export function builtLibrary(): string | undefined {
  const dir = libraryFolder();
  return fs.existsSync(path.join(dir, library)) ? dir : undefined;
}

/** Git checks that what it got has the hash of the commit. */
async function fetchCommit(dir: string, repository: string, ref: string): Promise<string> {
  fs.mkdirSync(dir);
  await run(dir, "git", "init", "-q");
  await run(dir, "git", "remote", "add", "origin", `https://github.com/${repository}.git`);
  await run(dir, "git", "fetch", "-q", "--depth", "1", "--filter=blob:none", "origin", ref);
  return await run(dir, "git", "rev-parse", "FETCH_HEAD");
}

function match(text: string, pattern: RegExp, what: string): string {
  const found = pattern.exec(text)?.[1];
  if (!found) {
    throw new Error(`Bun's source no longer names ${what} where build.ts looks for it`);
  }
  return found;
}

/** What is missing for a build, as far as that can be told without the network. */
function missing(): string | undefined {
  // The loader of glibc. Alpine Linux does not have it.
  if (process.arch !== "x64" || !fs.existsSync("/lib64/ld-linux-x86-64.so.2")) {
    return "it is built only on Linux x86-64 with glibc";
  }
  const tools = ["git", "clang++", "ld", "objcopy", "nm", "ar", "rustup"];
  const absent = tools.filter((tool) => !Bun.which(tool, { PATH: env["PATH"] ?? "" }));
  return absent.length > 0 ? `not installed: ${absent.join(", ")}` : undefined;
}

/** `ifPossible`: undefined, with a line on stderr, where something that a build needs is not installed. */
export async function buildLibrary(
  ifPossible: boolean,
  update?: string,
): Promise<string | undefined> {
  const built = update === undefined ? builtLibrary() : undefined;
  if (built) {
    return built;
  }
  const without = (why: string): undefined => {
    if (!ifPossible) {
      throw new Error(`cannot build Bun's zstd: ${why}`);
    }
    console.error(`Using the C zstd. Bun's faster one is optional; ${why}`);
  };
  const absent = missing();
  if (absent) {
    return without(absent);
  }

  fs.mkdirSync(cache, { recursive: true });
  const work = fs.mkdtempSync(path.join(cache, "build-"));
  try {
    const [bun, highway, crate] = ["bun", "highway", "crate"].map((d) => path.join(work, d)) as [
      string,
      string,
      string,
    ];
    const commit = await fetchCommit(bun, "oven-sh/bun", update ?? bunCommit());
    const toolchain = match(
      await run(bun, "git", "show", "FETCH_HEAD:rust-toolchain.toml"),
      /^channel = "(nightly-\d{4}-\d\d-\d\d)"$/m,
      "its Rust nightly",
    );
    if (!(await run(work, "rustup", "toolchain", "list")).includes(`${toolchain}-`)) {
      const install = ["toolchain", "install", toolchain, "--profile", "minimal"];
      if (ifPossible) {
        return without(`to get it, run: rustup ${install.join(" ")}`);
      }
      await run(work, "rustup", ...install);
    }
    // Build this library's own std with unwinding but without a backtrace symbolizer.
    const components = await run(
      work,
      "rustup",
      "component",
      "list",
      "--installed",
      "--toolchain",
      toolchain,
    );
    if (!components.split("\n").includes("rust-src")) {
      const add = ["component", "add", "rust-src", "--toolchain", toolchain];
      if (ifPossible) {
        return without(`rust-src is missing for ${toolchain}; run: bun native/bun-zstd/build.ts`);
      }
      await run(work, "rustup", ...add);
    }
    console.error(`Building Bun's zstd at ${commit.slice(0, 9)} with ${toolchain}`);
    await run(bun, "git", "sparse-checkout", "set", "src", "scripts/build");
    await run(bun, "git", "checkout", "-q", "FETCH_HEAD");

    const highwayCommit = match(
      fs.readFileSync(path.join(bun, "scripts/build/deps/highway.ts"), "utf8"),
      /^const HIGHWAY_COMMIT = "([0-9a-f]{40})";$/m,
      "the commit of Highway",
    );
    await fetchCommit(highway, "google/highway", highwayCommit);
    await run(highway, "git", "checkout", "-q", "FETCH_HEAD");

    // The crate, with the two files that Bun's own build generates.
    const generated = path.join(work, "generated");
    fs.mkdirSync(generated);
    fs.copyFileSync(path.join(here, "build_options.rs"), path.join(generated, "build_options.rs"));
    const generator = path.join(bun, "src/codegen/generate-removable-features.ts");
    await run(work, process.execPath, generator, `--root=${bun}`, `--codegen-path=${generated}`);
    for (const file of crateFiles) {
      fs.mkdirSync(path.dirname(path.join(crate, file)), { recursive: true });
      fs.copyFileSync(path.join(here, file), path.join(crate, file));
    }
    env["BUN_CODEGEN_DIR"] = generated;
    env["RUSTFLAGS"] = `--remap-path-prefix=${work}=/bun-zstd`;
    const cargo = ["run", toolchain, "cargo"];
    if (update !== undefined) {
      // Cargo keeps the versions that Bun uses and drops the crates that are not needed.
      fs.copyFileSync(path.join(bun, "Cargo.lock"), path.join(crate, "Cargo.lock"));
      await run(crate, "rustup", ...cargo, "metadata", "--format-version=1");
      fs.copyFileSync(path.join(crate, "Cargo.lock"), path.join(here, "Cargo.lock"));
      const before = bunCommit();
      fs.writeFileSync(path.join(here, "BUN_COMMIT"), `${commit}\n`);
      console.error(`https://github.com/oven-sh/bun/compare/${before}...${commit}`);
    }
    const rust = [
      "build",
      "-Zbuild-std=std,panic_unwind",
      "-Zbuild-std-features=panic-unwind",
      "--release",
      "--locked",
      "--target",
      target,
    ];
    const bindings = path.join(bun, "src/jsc/bindings");
    // Highway compiles this code for SSE2, SSSE3 and AVX2 here. Bun's own build has no copy for SSE2,
    // because Bun needs a newer processor than these programs do. Without the one for SSSE3, each
    // program is 320 KB smaller, and processors that have no AVX2 use the one for SSE2, which packs to
    // the same format. The list is in the source, where it overrides a flag of the compiler.
    for (const name of ["zstd_ladder", "zstd_stages"]) {
      const file = path.join(bindings, `highway_${name}.cpp`);
      const code = fs.readFileSync(file, "utf8");
      const list = match(code, /(#define HWY_DISABLED_TARGETS \()/, `the processors of ${name}`);
      fs.writeFileSync(file, code.replace(list, `${list}HWY_SSSE3 | `));
    }
    // Level 9 uses Lazy in every size class. It needs the brief and linked parsers only.
    // Check the pinned source before dropping the optimal parser for both vector targets.
    const encoder = path.join(bun, "src/zstd/encoder");
    const levels = fs.readFileSync(path.join(encoder, "levels.rs"), "utf8");
    const rows = [...levels.matchAll(/\(\[[\d, ]+\], (\w+)\),/g)];
    if (rows.length !== 4 * 23 || [0, 1, 2, 3].some((i) => rows[i * 23 + 9]?.[1] !== "Lazy")) {
      throw new Error("Check the parsers used at level 9 in Bun's levels.rs");
    }
    const ladder = path.join(bindings, "highway_zstd_ladder.cpp");
    const source = fs.readFileSync(ladder, "utf8");
    const optimal = match(
      source,
      /(if \(r->parser < kOptimalOfOne\)\s+(return [^;]+;)\s+return [^;]*SearchOptimal[^;]*;)/,
      "the optimal parser",
    );
    fs.writeFileSync(
      ladder,
      source.replace(
        optimal,
        match(optimal, /(return [^;]*SearchLinked[^;]*;)/, "the linked parser"),
      ),
    );

    // The caller supplies whole blocks and never requests workers. Keep the worker code
    // type-checked when Bun changes, but let the compiler discard it.
    const stream = path.join(encoder, "stream.rs");
    const codeOfStream = fs.readFileSync(stream, "utf8");
    const start = match(codeOfStream, /(if self\.request\.workers > 0)/, "the worker count");
    const step = match(
      codeOfStream,
      /(frame\.step\(&mut self\.pool, input, out, directive\)\?)/,
      "the worker call",
    );
    fs.writeFileSync(
      stream,
      codeOfStream
        .replace(start, "if false && self.request.workers > 0")
        .replace(step, `if false { ${step} } else { return Err(Error::Internal) }`),
    );
    const compilers = [run(crate, "rustup", ...cargo, ...rust)];

    const objects = [
      ...["zstd", "zstd_ladder", "zstd_stages"].map((n) => `${bindings}/highway_${n}.cpp`),
      `${highway}/hwy/targets.cc`,
    ].map((source) => {
      const object = path.join(work, `${path.parse(source).name}.o`);
      compilers.push(
        run(
          work,
          "clang++",
          ...["-c", source, "-o", object, "-O3", "-std=c++23", "-fPIC", "-DNDEBUG", "-w"],
          ...["-fno-exceptions", "-fno-rtti", `-ffile-prefix-map=${work}=/bun-zstd`],
          // Their only static of this kind chooses the code for the processor, the same in every
          // thread. A lock around it would make every program need libstdc++.
          "-fno-threadsafe-statics",
          ...["-DHWY_STATIC_DEFINE", "-DHWY_DISABLED_TARGETS=HWY_ALL_SVE-HWY_SVE2_128"],
          ...[`-I${highway}`, `-I${highway}/hwy`, `-I${bindings}`],
        ),
      );
      return object;
    });
    const results = await Promise.allSettled(compilers);
    for (const result of results) {
      if (result.status === "rejected") {
        throw result.reason;
      }
    }

    // One object with only the names of src/lib.rs visible, or this copy of Rust's standard library
    // would clash with that of the program.
    const code = fs.readFileSync(path.join(here, "src/lib.rs"), "utf8");
    const names = [...code.matchAll(/ fn (talon_bunzstd_\w+)/g)].map((m) => m[1]!);
    const archive = path.join(crate, "target", target, "release/libtalonsearch_bunzstd.a");
    // `ld` takes only what is needed from an archive. Without groups, the next link cannot replace
    // a part of this copy with that of the program.
    const vectors = path.join(work, "vectors.a");
    await run(work, "ar", "rcs", vectors, ...objects);
    const joined = path.join(work, "joined.o");
    const roots = names.map((name) => `--undefined=${name}`);
    await run(
      work,
      "ld",
      "-r",
      "--gc-sections",
      "--force-group-allocation",
      ...roots,
      "-o",
      joined,
      archive,
      vectors,
    );
    const keep = names.map((name) => `--keep-global-symbol=${name}`);
    await run(work, "objcopy", "--strip-debug", ...keep, joined);
    const foreign = (await run(work, "nm", "--undefined-only", "--format=just-symbols", joined))
      .split("\n")
      .filter((name) => /^(_Z|__cxa_(?!thread_atexit_impl)|bun|Bun|highway)/.test(name));
    if (foreign.length > 0) {
      throw new Error(`the library needs functions that it does not have: ${foreign.join(", ")}`);
    }

    const done = path.join(work, "done");
    fs.mkdirSync(done);
    await run(work, "ar", "rcsD", path.join(done, library), joined);
    const dir = libraryFolder();
    fs.rmSync(dir, { recursive: true, force: true });
    fs.renameSync(done, dir);
    return dir;
  } finally {
    fs.rmSync(work, { recursive: true, force: true });
  }
}

if (import.meta.main) {
  const [option, ref, ...rest] = process.argv.slice(2);
  const isKnown = option === undefined || option === "--update" || option === "--if-possible";
  if (!isKnown || rest.length > 0 || (ref !== undefined && option !== "--update")) {
    console.error("usage: build.ts [--if-possible | --update [commit]]");
    process.exit(2);
  }
  try {
    const update = option === "--update" ? (ref ?? "main") : undefined;
    console.log((await buildLibrary(option === "--if-possible", update)) ?? "");
  } catch (error) {
    console.error(error instanceof Error ? error.message : error);
    process.exit(1);
  }
}

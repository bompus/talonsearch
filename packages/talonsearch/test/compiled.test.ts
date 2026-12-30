import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { nativeLibFilename } from "../src/native-core.ts";

const LIB = nativeLibFilename();
const PACKAGE = `node_modules/@bompus/talonsearch-${process.platform}-${process.arch}`;
const exe = process.platform === "win32" ? ".exe" : "";

test("a compiled program takes the library beside it or the installed one, never one in the current folder", () => {
  const dir = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), "talon_compiled_"));
  const add = (file: string): string => {
    const to = path.join(dir, file);
    fs.mkdirSync(path.dirname(to), { recursive: true });
    fs.writeFileSync(to, "");
    return to;
  };
  for (const file of [`target/release/${LIB}`, `${PACKAGE}/${LIB}`, `lib/${LIB}`, LIB]) {
    add(`hostile/${file}`);
  }
  fs.writeFileSync(path.join(dir, "hostile", PACKAGE, "package.json"), "{}");
  const module = JSON.stringify(path.resolve(import.meta.dir, "../src/native-bun.ts"));
  fs.writeFileSync(
    path.join(dir, "main.ts"),
    `import { resolveNativeLibraryPath } from ${module};
    try { console.log(resolveNativeLibraryPath()); } catch (e) { console.log(String(e)); }`,
  );
  fs.mkdirSync(path.join(dir, "app"));
  const programs = [[], ["--bytecode"]].map((options, i) => {
    const program = path.join(dir, `app/program${i}${exe}`);
    const args = [
      "build",
      "--compile",
      ...options,
      path.join(dir, "main.ts"),
      "--outfile",
      program,
    ];
    const built = spawnSync(process.execPath, args, { encoding: "utf8" });
    expect(built.status, built.stderr).toBe(0);
    return program;
  });
  const found = (): string[] =>
    programs.map((program) => {
      const env = { ...process.env, TALONSEARCH_LIB_PATH: "", TALONSEARCH_PREFIX: "", HOME: dir };
      return spawnSync(program, {
        cwd: path.join(dir, "hostile"),
        env,
        encoding: "utf8",
      }).stdout.trim();
    });
  for (const said of found()) {
    expect(said).toContain("Could not locate TalonSearch native library");
  }
  // Each comes before the ones above it.
  for (const file of [".local/lib", `app/${PACKAGE}`, "app/lib", "app"]) {
    const right = add(`${file}/${LIB}`);
    expect(found(), file).toEqual([right, right]);
  }
}, 30_000);

test("a bundled program takes no library from the folders above it, which can belong to others", () => {
  const dir = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), "talon_bundled_"));
  const add = (file: string): string => {
    const to = path.join(dir, file);
    fs.mkdirSync(path.dirname(to), { recursive: true });
    fs.writeFileSync(to, "");
    return to;
  };
  const resolved = (at: string, module: string): string => {
    const outdir = path.join(dir, at);
    const source = path.resolve(import.meta.dir, `../src/${module}.ts`);
    const args = ["build", "--target=bun", source, "--outdir", outdir];
    const built = spawnSync(process.execPath, args, { encoding: "utf8" });
    expect(built.status, built.stderr).toBe(0);
    const program = `import { resolveNativeLibraryPath } from ${JSON.stringify(path.join(outdir, `${module}.js`))};
      console.log(resolveNativeLibraryPath());`;
    const env = { ...process.env, TALONSEARCH_LIB_PATH: "", TALONSEARCH_PREFIX: "", HOME: dir };
    const run = spawnSync(process.execPath, ["-e", program], { cwd: dir, env, encoding: "utf8" });
    return run.stdout.trim() || run.stderr;
  };
  const installed = add(`.local/lib/${LIB}`);
  add(`target/release/${LIB}`);
  add(`build/lib/${LIB}`);
  add("build/build-info.json");
  const release = "share/talonsearch/releases/1a2b3c";
  const ofRelease = add(`${release}/lib/${LIB}`);
  const ofCheckout = add(`checkout/target/release/${LIB}`);
  for (const module of ["native", "native-bun"]) {
    expect(resolved("build/app/dist", module)).toBe(installed);
    expect(resolved(`${release}/sdk/dist`, module)).toBe(ofRelease);
    expect(resolved("checkout/packages/talonsearch/dist", module)).toBe(ofCheckout);
  }
}, 30_000);

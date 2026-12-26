import { afterEach, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import pkg from "../package.json";

const ROOT = path.resolve(import.meta.dir, "../../..");
const SCRIPT = path.join(ROOT, "scripts/take-built.ts");
const MODULES = fs
  .readdirSync(path.resolve(import.meta.dir, "../src"))
  .map((file) => file.replace(/\.ts$/, ""));
const PLATFORMS = {
  "darwin-arm64": "libtalonsearch_ffi.dylib",
  "darwin-x64": "libtalonsearch_ffi.dylib",
  "linux-arm64": "libtalonsearch_ffi.so",
  "linux-x64": "libtalonsearch_ffi.so",
  "win32-x64": "talonsearch_ffi.dll",
};
const WHEELS = [
  "any",
  "macosx_10_12_x86_64",
  "macosx_11_0_arm64",
  "manylinux_2_34_aarch64",
  "manylinux_2_34_x86_64",
  "win_amd64",
].map((platform) => `talonsearch-${pkg.version}-py3-none-${platform}.whl`);
const dirs: string[] = [];

afterEach(() => {
  for (const d of dirs.splice(0)) {
    fs.rmSync(d, { recursive: true, force: true });
  }
});

/** What the build jobs upload, each file with its own name as content. */
function setup() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "talon_publish_"));
  dirs.push(dir);
  const add = (file: string, text = path.basename(file)): void => {
    const to = path.join(dir, "built", file);
    fs.mkdirSync(path.dirname(to), { recursive: true });
    fs.writeFileSync(to, text);
  };
  for (const name of MODULES) {
    add(`npm-types/${name}.d.ts`);
  }
  for (const [platform, library] of Object.entries(PLATFORMS)) {
    add(`npm-${platform}/${library}`);
    add(`release-${platform}/talonsearch-v${pkg.version}-${platform}.tar.gz`);
  }
  for (const wheel of WHEELS) {
    add(`release-python/${wheel}`);
  }
  return {
    dir,
    add,
    run: (what: string) => {
      // The release has no Bun in the jobs that run this.
      const r = spawnSync("node", [SCRIPT, what, "built", "out"], {
        cwd: dir,
        encoding: "utf8",
      });
      const out = path.join(dir, "out");
      const files = fs.existsSync(out)
        ? fs
            .readdirSync(out, { recursive: true, withFileTypes: true })
            .filter((e) => !e.isDirectory())
            .map((e) => path.relative(out, path.join(e.parentPath, e.name)).replaceAll("\\", "/"))
        : [];
      return { code: r.status, err: r.stderr, files: files.toSorted() };
    },
  };
}

test("makes the npm packages from the checkout and the named files only", () => {
  const { dir, add, run } = setup();
  // Each of these would change what npm publishes, or where to.
  for (const name of ["npm-types", "npm-linux-x64"]) {
    add(`${name}/.npmrc`, "registry=https://example.com/");
    add(`${name}/.git/HEAD`, "ref: /proc/self/environ");
    add(`${name}/package.json`, `{"publishConfig":{"registry":"https://example.com/"}}`);
    add(`${name}/README.md`, "not ours");
    add(`${name}/http.js`, "not ours");
  }
  const { code, files } = run("npm");
  expect(code).toBe(0);
  const native = Object.entries(PLATFORMS).flatMap(([platform, library]) =>
    ["LICENSE", "README.md", library, "package.json"].map((f) => `@talonsearch/${platform}/${f}`),
  );
  const js = MODULES.flatMap((name) => [`dist/${name}.d.ts`, `dist/${name}.js`]);
  const main = ["LICENSE", "README.md", "package.json", ...js].map((f) => `talonsearch/${f}`);
  const notices = [
    "linux-x64/LICENSE-bun-zstd",
    "linux-x64/LICENSE-bun-malloc",
    "linux-arm64/LICENSE-bun-malloc",
  ].map((f) => `@talonsearch/${f}`);
  expect(files).toEqual([...native, ...notices, ...main].toSorted());

  const read = (file: string): string => fs.readFileSync(path.join(dir, "out", file), "utf8");
  expect(JSON.parse(read("talonsearch/package.json"))).toEqual(pkg);
  expect(read("talonsearch/dist/http.d.ts")).toBe("http.d.ts");
  expect(read("talonsearch/dist/http.js")).toContain("class TalonHttpClient");
  expect(JSON.parse(read("@talonsearch/win32-x64/package.json"))).toMatchObject({
    name: "@talonsearch/win32-x64",
    version: pkg.version,
    os: ["win32"],
    cpu: ["x64"],
    files: ["talonsearch_ffi.dll", "LICENSE", "README.md"],
  });
  expect(read("@talonsearch/linux-x64/README.md")).toContain("Precompiled native FFI binary");
});

test("makes the JavaScript that tsc makes, and it loads in Node and Bun", () => {
  const { dir, run } = setup();
  expect(run("npm").code).toBe(0);
  const tsc = spawnSync(process.execPath, ["run", "build:pkg", "--outDir", path.join(dir, "tsc")], {
    cwd: ROOT,
    encoding: "utf8",
  });
  expect(tsc.status, tsc.stdout + tsc.stderr).toBe(0);

  // Printed again without comments and spacing, which is all that may differ. The parser takes no
  // TypeScript.
  const js = new Bun.Transpiler({ loader: "js", minifyWhitespace: true });
  const code = (file: string): string =>
    js.transformSync(fs.readFileSync(path.join(dir, file), "utf8"));
  for (const name of MODULES) {
    const made = code(`out/talonsearch/dist/${name}.js`);
    expect(made).toBe(code(`tsc/${name}.js`));
    expect(made).not.toMatch(/from ?"[^"]*\.ts"/);
  }

  fs.mkdirSync(path.join(dir, "node_modules"));
  fs.renameSync(path.join(dir, "out/talonsearch"), path.join(dir, "node_modules/talonsearch"));
  fs.writeFileSync(path.join(dir, "tsc/package.json"), `{"type":"module"}`);
  fs.writeFileSync(
    path.join(dir, "load.mjs"),
    `const [entry, file] = process.argv.slice(2);
const names = async (from) => Object.keys(await import(from)).join();
console.log(await names(entry), await names(file));`,
  );
  for (const runtime of ["node", process.execPath]) {
    const bun = runtime !== "node";
    for (const [entry, target] of Object.entries(pkg.exports)) {
      // `bun:ffi` is only in Bun.
      if (entry === "./native/bun" && !bun) {
        continue;
      }
      const file = bun && "bun" in target ? target.bun.default : target.default;
      const r = spawnSync(
        runtime,
        ["load.mjs", path.posix.join("talonsearch", entry), file.replace("./dist", "./tsc")],
        { cwd: dir, encoding: "utf8" },
      );
      expect(r.status, r.stderr).toBe(0);
      const [made, expected] = r.stdout.trim().split(" ");
      expect(made).toContain("Talon");
      expect(made).toBe(expected);
    }
  }
});

test("takes the release files by name", () => {
  const { add, run } = setup();
  add("release-linux-x64/--repo=example.tar.gz");
  const { code, files } = run("release");
  expect(code).toBe(0);
  expect(files).toEqual([
    ...WHEELS,
    ...Object.keys(PLATFORMS).map((p) => `talonsearch-v${pkg.version}-${p}.tar.gz`),
  ]);
});

test("takes the wheels by name", () => {
  const { add, run } = setup();
  add("release-python/other-1.0-py3-none-any.whl");
  expect(run("wheels")).toMatchObject({ code: 0, files: WHEELS });
});

test("Bun finds the library of the installed package from any folder", () => {
  const { dir, run } = setup();
  expect(run("npm").code).toBe(0);
  fs.renameSync(path.join(dir, "out"), path.join(dir, "node_modules"));
  const dist = path.join(dir, "node_modules/talonsearch/dist/native-bun.js");
  const platform = `${process.platform}-${process.arch}`;
  const elsewhere = path.join(dir, "elsewhere");
  fs.mkdirSync(elsewhere);
  const r = spawnSync(
    process.execPath,
    ["-p", `(await import(${JSON.stringify(dist)})).resolveNativeLibraryPath()`],
    { cwd: elsewhere, encoding: "utf8", env: { ...process.env, TALONSEARCH_LIB_PATH: "" } },
  );
  expect(r.stdout.trim(), r.stderr).toContain(path.join("node_modules", "@talonsearch", platform));
});

test.skipIf(process.platform === "win32")("refuses a link and a missing file", () => {
  for (const [what, file] of [
    ["npm", "npm-types/index.d.ts"],
    ["npm", "npm-linux-x64/libtalonsearch_ffi.so"],
    ["npm", "npm-linux-x64"],
    ["npm", ""],
    ["wheels", `release-python/${WHEELS[0]}`],
    ["release", `release-python/${WHEELS[0]}`],
  ] as const) {
    const { dir, run } = setup();
    const at = path.join(dir, "built", file);
    fs.renameSync(at, path.join(dir, "elsewhere"));
    expect(run(what)).toMatchObject({ code: 1, err: expect.stringContaining("ENOENT") });
    fs.rmSync(path.join(dir, "out"), { recursive: true });
    fs.symlinkSync(path.join(dir, "elsewhere"), at);
    expect(run(what)).toMatchObject({ code: 1, err: expect.stringContaining("not a plain file") });
  }
});
